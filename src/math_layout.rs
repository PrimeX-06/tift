//! Lossless mathematical whitespace edits and native display-line planning.

use crate::docstrip::MacrocodeBoundary;
use crate::edit_plan::EditPlan;
use crate::parse_context::ParseContext;
use crate::source_model::SourceModel;
use crate::{CompiledConfig, FileKind, FormatError, code_layout, docstrip, syntax, trivia};
use modes::MathModes;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::ops::Range;
use symbols::{DelimiterRole, MathClass};
use unicode_width::UnicodeWidthStr;

mod balanced;
mod modes;
mod relations;
mod symbols;
pub(crate) use symbols::known_command as known_math_command;

/// Whitespace and line-breaking policy for recognized mathematical regions.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct MathConfig {
    /// Master switch for mathematical whitespace and display layout.
    pub enabled: bool,
    /// Normalize horizontal whitespace inside recognized mathematics.
    pub spacing: bool,
    /// Layout policy for single-formula displays; inline and grid math stay atomic.
    pub wrap: MathWrap,
    /// Preferred operator classes, highest first. Empty uses the standard operator order.
    pub break_priority: Vec<MathBreakKind>,
}

/// Operator class used to rank potential line breaks in display math.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MathBreakKind {
    /// Break at an eligible relation, such as `=` or `\leq`.
    Relation,
    /// Break at a binary plus, minus, or plus-or-minus sign; unary signs stay with their operands.
    Additive,
    /// Break at recognized product or division operators. Listing this class also permits `\cdot`.
    Multiplicative,
    /// Break at remaining eligible binary operators outside the additive and multiplicative classes.
    Binary,
}

/// Line-breaking policy for single-formula displays.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MathWrap {
    /// Keep display line breaks; the separate `spacing` option still controls horizontal whitespace.
    Preserve,
    /// Join an eligible display's formula on one line, even if it exceeds the wrap width.
    /// The opening and closing delimiters can remain on separate lines.
    SingleLine,
    /// Split an over-width formula at eligible operator boundaries when a safe layout is available.
    #[default]
    Break,
}

impl Default for MathConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            spacing: true,
            wrap: MathWrap::Break,
            break_priority: Vec::new(),
        }
    }
}

/// Validate mathematical-layout settings.
///
/// # Errors
///
/// Returns an error when the configured break priorities contain duplicates.
pub fn validate(config: &MathConfig) -> Result<(), String> {
    for (index, kind) in config.break_priority.iter().enumerate() {
        if config.break_priority[..index].contains(kind) {
            return Err("math.break-priority must not contain duplicate operator classes".into());
        }
    }
    Ok(())
}

pub(crate) fn is_active(source: &str, config: &CompiledConfig) -> bool {
    config.config.math.enabled
        && (!config.config.syntax.environment_aliases.is_empty()
            || !config.config.syntax.inferred_environment_aliases.is_empty()
            || !config.config.syntax.environment_alias_events.is_empty()
            || source.contains('$')
            || memchr::memchr_iter(b'\\', source.as_bytes()).any(|start| {
                command_at(source, start).is_some_and(|(name, end)| {
                    matches!(name, "(" | "[")
                        || matches!(name, "hypo" | "infer" | "ellipsis" | "delims")
                        || matches!(
                            name,
                            "NewDerivative"
                                | "RenewDerivative"
                                | "ProvideDerivative"
                                | "DeclareDerivative"
                                | "NewDifferential"
                                | "RenewDifferential"
                                | "ProvideDifferential"
                                | "DeclareDifferential"
                        )
                        || modes::command_signature(name)
                            .is_some_and(|signature| signature.domains.contains(['M', 'I']))
                        || name == "begin"
                            && source[end..]
                                .trim_start()
                                .strip_prefix('{')
                                .and_then(|rest| rest.split_once('}'))
                                .is_some_and(|(name, _)| modes::is_math_environment(name))
                })
            })
            || crate::packages::math::has_extensions(source))
}

pub(crate) fn format_math_with_context<'s>(
    source: &'s str,
    kind: FileKind,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<Cow<'s, str>, FormatError> {
    let formatted_bodies = if config.config.math.enabled
        && config.config.code.expl3
        && config.config.protect.format_macro_bodies
        && matches!(kind, FileKind::Tex | FileKind::Style | FileKind::Class)
        && crate::code_layout::has_expl3_marker(source)
    {
        let protected = parsing.expl3_protected_ranges(source)?;
        let parsed = parsing.snapshot(source, false, false)?;
        let model = parsed
            .metadata
            .exposed_model(source, &config.config, &protected);
        let mut edits = EditPlan::new();
        let mut cursor = 0;
        for declaration in model.declarations() {
            if declaration.body.start < cursor
                || !syntax::command_at(source, declaration.span.start)
                    .is_some_and(|(name, _)| name.starts_with("cs_"))
            {
                continue;
            }
            let body = &source[declaration.body.clone()];
            let mut inner = ParseContext::new(config);
            let Ok(formatted) = format_math_with_context(body, kind, config, &mut inner) else {
                continue;
            };
            if formatted != body {
                edits.replace(declaration.body.clone(), formatted);
                cursor = declaration.body.end;
            }
        }
        if edits.is_empty() {
            None
        } else {
            Some(edits.apply_ordered(source)?)
        }
    } else {
        None
    };
    let Some(formatted_bodies) = formatted_bodies else {
        return format_math_snapshot(source, kind, config, parsing);
    };
    match format_math_snapshot(&formatted_bodies, kind, config, parsing)? {
        Cow::Owned(output) => Ok(Cow::Owned(output)),
        Cow::Borrowed(_) => Ok(Cow::Owned(formatted_bodies)),
    }
}

fn format_math_snapshot<'s>(
    source: &'s str,
    kind: FileKind,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<Cow<'s, str>, FormatError> {
    if !config.config.math.enabled || kind == FileKind::Bibtex {
        return Ok(Cow::Borrowed(source));
    }
    if kind == FileKind::Dtx {
        return format_documented_math(source, config);
    }
    let mut protected = math_protection(source, config, parsing)?;
    if kind == FileKind::Ins {
        protected.extend(docstrip::preamble_ranges(source, &protected));
        protected = code_layout::merged(protected);
    }
    let mut modes = MathModes::build(source, config, &protected, parsing)?;
    let mut editor = Editor::new(source, config, &modes, &protected);
    if config.config.math.spacing {
        for region in &modes.regions {
            if valid_sized_delimiters(source, &region.body, &modes) {
                editor.format_region(region);
            }
        }
    }
    if config.config.math.wrap == MathWrap::Preserve
        || !modes.regions.iter().any(|region| region.display.is_some())
    {
        return Ok(editor.finish(source));
    }
    if editor.edits.is_empty() {
        return layout_displays(source, config, &modes, &protected);
    }
    let (normalized, positions) = editor.finish_mapped(source);
    if normalized == source {
        return layout_displays(source, config, &modes, &protected);
    }
    // Whitespace edits preserve math tokens and their argument domains. Inline
    // documents need no display pass; displays reuse the already parsed modes
    // after projecting their byte positions through the effective edits.
    if modes.remap(&positions).is_some()
        && protected
            .iter_mut()
            .try_for_each(|range| positions.remap_range(range))
            .is_some()
    {
        return match layout_displays(&normalized, config, &modes, &protected)? {
            Cow::Borrowed(_) => Ok(Cow::Owned(normalized)),
            Cow::Owned(output) => Ok(Cow::Owned(output)),
        };
    }
    match break_displays(&normalized, kind, config, parsing)? {
        Cow::Borrowed(_) => Ok(Cow::Owned(normalized)),
        Cow::Owned(output) => Ok(Cow::Owned(output)),
    }
}

/// Effective, nonoverlapping whitespace edits in source order. A boundary
/// inside replaced whitespace is ambiguous and requests the full-parser path.
struct PositionMap {
    edits: Vec<(Range<usize>, usize)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InsertionSide {
    Before,
    After,
}

impl PositionMap {
    fn position(&self, at: usize, side: InsertionSide) -> Option<usize> {
        let index = self.edits.partition_point(|(range, _)| {
            range.end < at || range.end == at && (!range.is_empty() || side == InsertionSide::After)
        });
        if self
            .edits
            .get(index)
            .is_some_and(|(range, _)| range.start < at && at < range.end)
        {
            return None;
        }
        match index.checked_sub(1).map(|index| &self.edits[index]) {
            Some((range, new_end)) => new_end.checked_add(at - range.end),
            None => Some(at),
        }
    }

    fn remap_range(&self, range: &mut Range<usize>) -> Option<()> {
        // Inserted gaps at a token boundary belong outside that token. This
        // also keeps an unbraced argument from absorbing the following space.
        let start_side = if range.start == range.end {
            InsertionSide::Before
        } else {
            InsertionSide::After
        };
        let start = self.position(range.start, start_side)?;
        let end = self.position(range.end, InsertionSide::Before)?;
        if start > end {
            return None;
        }
        *range = start..end;
        Some(())
    }
}

fn format_documented_math<'s>(
    source: &'s str,
    config: &CompiledConfig,
) -> Result<Cow<'s, str>, FormatError> {
    // Executable code and documentation carry independent TeX state. A code
    // catcode assignment or open group cannot hide documentation environments.
    // Executable fragments were handled with their own scopes by docstrip.
    let documentation_config = docstrip::documentation_config(
        SourceModel::from_declaration_source(source, &config.config).document_class(),
        config,
    )?;
    let documentation_config = documentation_config.as_ref().unwrap_or(config);
    if !documentation_config.config.math.spacing {
        return Ok(Cow::Borrowed(source));
    }
    let (documentation, margins) = documentation_source(
        source,
        &docstrip::literal_regions(source, config.config.docinput_listing)?,
    );
    let source_model = SourceModel::analyze(&documentation, documentation_config);
    // Each contiguous documentation fragment already received normal layout. A
    // shared math pass can additionally resolve scopes spanning a listing when
    // the complete documentation view has a validated token and block tree.
    if source_model.structure.is_none() || source_model.has_errors() {
        return Ok(Cow::Borrowed(source));
    }
    let mut protected = source_model.protected_ranges().to_vec();
    let mut documentation_parsing =
        ParseContext::with_model(documentation_config, Some(source_model));
    let math_modes = MathModes::build(
        &documentation,
        documentation_config,
        &protected,
        &mut documentation_parsing,
    )?;
    protected.extend(margins);
    protected = code_layout::merged(protected);
    let mut editor = Editor::new(
        &documentation,
        documentation_config,
        &math_modes,
        &protected,
    );
    for region in &math_modes.regions {
        if valid_sized_delimiters(&documentation, &region.body, &math_modes) {
            editor.format_region(region);
        }
    }
    Ok(editor.finish(source))
}

fn math_protection(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<Vec<Range<usize>>, FormatError> {
    let mut protected = if config.config.code.expl3 && crate::code_layout::has_expl3_marker(source)
    {
        parsing.expl3_protected_ranges(source)
    } else {
        Ok(parsing.snapshot(source, false, false)?.protected.clone())
    }?;
    // Ordinary math documents need neither the expl3 declaration reader nor
    // the SVN metadata reader. Both readers operate on literal commands.
    let definitions = config.config.protect.macro_bodies
        && config.config.code.expl3
        && (source.contains(r"\cs_") || source.contains(r"\prg_"));
    let metadata = source.contains("SVN") || source.contains(r"\GetIdInfo");
    if !definitions && !metadata {
        return Ok(protected);
    }

    let original_count = protected.len();
    let mut cursor = 0;
    let mut protection_index = 0;
    while let Some(next) = memchr::memchr2(b'\\', b'%', &source.as_bytes()[cursor..]) {
        let start = cursor + next;
        let existing = &protected[..original_count];
        while existing
            .get(protection_index)
            .is_some_and(|r| r.end <= start)
        {
            protection_index += 1;
        }
        if let Some(range) = existing.get(protection_index).filter(|r| r.start <= start) {
            cursor = range.end;
            continue;
        }
        if source.as_bytes()[start] == b'%' {
            cursor = source[start..]
                .find('\n')
                .map_or(source.len(), |lf| start + lf + 1);
            continue;
        }
        let Some((name, end)) = syntax::command_at(source, start) else {
            break;
        };
        let hidden = if definitions && (name.starts_with("cs_") || name.starts_with("prg_")) {
            syntax::expl3_definition_body(source, name, end)
        } else if metadata {
            file_metadata_argument(source, name, end)
        } else {
            None
        };
        if let Some(range) = hidden {
            cursor = range.end;
            protected.push(range);
        } else {
            cursor = end;
        }
    }
    if protected.len() != original_count {
        protected = code_layout::merged(protected);
    }
    Ok(protected)
}

/// SVN keywords and expl3 file IDs can contain dollar signs which the
/// metadata readers consume as data.
fn file_metadata_argument(source: &str, name: &str, end: usize) -> Option<Range<usize>> {
    match name {
        "ProvidesPackageSVN" | "ProvidesClassSVN" | "ProvidesFileSVN" => {
            let mut start = trivia::skip(source, end);
            if source.as_bytes().get(start) == Some(&b'[') {
                let close = syntax::balanced_end(source, start, b'[', b']')?;
                start = trivia::skip(source, close);
            }
            Some(start..syntax::balanced_end(source, start, b'{', b'}')?)
        }
        "GetIdInfo" => {
            let start = skip_space(source, end, source.len());
            source[start..].strip_prefix('$')?;
            let close = memchr::memchr_iter(b'$', &source.as_bytes()[start + 1..])
                .map(|offset| start + 1 + offset)
                .find(|&at| !syntax::is_escaped(source, at))?;
            Some(start..close + 1)
        }
        _ => None,
    }
}

#[derive(Clone)]
struct Atom {
    range: Range<usize>,
    class: MathClass,
    delimiter: Option<DelimiterRole>,
    command: bool,
    unary: bool,
    barrier: bool,
}

fn whitespace(text: &str) -> bool {
    text.bytes().all(|byte| byte.is_ascii_whitespace())
}

fn overlaps(ranges: &[Range<usize>], range: &Range<usize>) -> bool {
    let first = ranges.partition_point(|entry| entry.end <= range.start);
    ranges
        .get(first)
        .is_some_and(|entry| entry.start < range.end)
}

/// TeX math control words end before script markers and punctuation.
fn command_at(source: &str, start: usize) -> Option<(&str, usize)> {
    if source.as_bytes().get(start) != Some(&b'\\') {
        return None;
    }
    let mut end = start + 1;
    let character = source[end..].chars().next()?;
    if character.is_ascii_alphabetic() || character == '@' {
        while source
            .as_bytes()
            .get(end)
            .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'@')
        {
            end += 1;
        }
        if source.as_bytes().get(end) == Some(&b'*') {
            end += 1;
        }
    } else {
        end += character.len_utf8();
    }
    Some((&source[start + 1..end], end))
}

const fn skip_space(source: &str, mut cursor: usize, end: usize) -> usize {
    while cursor < end && source.as_bytes()[cursor].is_ascii_whitespace() {
        cursor += 1;
    }
    cursor
}

fn contains_math_comment(body: &str) -> bool {
    body.match_indices('%')
        .any(|(at, _)| !syntax::is_escaped(body, at))
}

fn sized_hbox_end(source: &str, after: usize) -> Option<usize> {
    let spec = trivia::skip(source, after);
    if !(source[spec..]
        .get(..2)
        .is_some_and(|s| s.eq_ignore_ascii_case("to"))
        || source[spec..]
            .get(..6)
            .is_some_and(|s| s.eq_ignore_ascii_case("spread")))
    {
        return None;
    }
    let group = syntax::parameter_text_end(source, spec)?;
    syntax::balanced_end(source, group, b'{', b'}')
}

// Preserve adjacent groups when the command has no trusted math signature.
fn opaque_arguments(
    source: &str,
    mut cursor: usize,
    end: usize,
) -> impl Iterator<Item = Range<usize>> {
    std::iter::from_fn(move || {
        loop {
            cursor = skip_space(source, cursor, end);
            if cursor >= end || source.as_bytes()[cursor] != b'%' {
                break;
            }
            cursor += source[cursor..end].find('\n')? + 1;
        }
        let start = cursor;
        let prefix = &source[..end];
        let finish = match prefix.as_bytes().get(start)? {
            b'[' => syntax::math_optional_argument_end(prefix, start),
            b'{' => syntax::balanced_end(prefix, start, b'{', b'}'),
            _ => None,
        }?;
        cursor = finish;
        Some(start..finish)
    })
}

/// Replace documentation margins in a same-length scan buffer, then keep their
/// original byte ranges protected when projecting whitespace edits.
fn documentation_source(source: &str, literals: &[Range<usize>]) -> (String, Vec<Range<usize>>) {
    let mut documentation_bytes: Vec<u8> = source
        .bytes()
        .map(|byte| {
            if matches!(byte, b'\r' | b'\n') {
                byte
            } else {
                b' '
            }
        })
        .collect();
    let mut margins = Vec::new();
    let mut offset = 0;
    let mut macrocode = false;
    let mut literals = literals.iter().peekable();
    for line in source.split_inclusive('\n') {
        while literals.next_if(|range| range.end <= offset).is_some() {}
        if literals.peek().is_some_and(|range| range.contains(&offset)) {
            offset += line.len();
            continue;
        }
        let trimmed = line.trim_start_matches([' ', '\t']);
        let documentation = trimmed.strip_prefix('%');
        if let Some(boundary) = docstrip::macrocode_boundary(line) {
            macrocode = matches!(boundary, MacrocodeBoundary::Begin);
        } else if !macrocode
            && documentation.is_some_and(|text| {
                !text.starts_with(['%', '<'])
                    && !["\\iffalse", "\\fi"]
                        .iter()
                        .any(|command| text.trim_start().starts_with(command))
            })
        {
            let margin = offset + line.len() - trimmed.len();
            documentation_bytes[offset..offset + line.len()].copy_from_slice(line.as_bytes());
            if !documentation.is_some_and(|text| text.trim_start().starts_with("tift:")) {
                documentation_bytes[margin] = b' ';
            }
            margins.push(margin..margin + 1);
        }
        offset += line.len();
    }
    (
        String::from_utf8(documentation_bytes).expect("whole UTF-8 source lines were copied"),
        margins,
    )
}

fn valid_sized_delimiters(source: &str, range: &Range<usize>, modes: &MathModes) -> bool {
    let bytes = source[range.clone()].as_bytes();
    if ![b"\\left".as_slice(), b"\\right", b"\\middle"]
        .iter()
        .any(|name| memchr::memmem::find(bytes, name).is_some())
    {
        return true;
    }
    let mut depth = 0usize;
    let mut scopes = Vec::new();
    let mut literal = BTreeMap::new();
    let mut cursor = range.start;
    while cursor < range.end {
        if let Some(&end) = literal.get(&cursor) {
            cursor = end;
        } else if source.as_bytes()[cursor] == b'%' {
            cursor = source[cursor..range.end]
                .find('\n')
                .map_or(range.end, |offset| cursor + offset + 1);
        } else if let Some((name, end)) = command_at(source, cursor) {
            let overridden = modes.is_overridden(name.trim_end_matches('*'), cursor);
            if let Some(signature) = (!overridden)
                .then(|| modes.signature_at(name, cursor))
                .flatten()
            {
                for argument in modes
                    .arguments_at(source, cursor, end, range.end, signature)
                    .iter()
                {
                    if argument.domain == b'U' {
                        literal.insert(argument.range.start, argument.range.end);
                    }
                }
            } else if (overridden || !symbols::known_command(name.trim_end_matches('*')))
                && !matches!(name, "left" | "right" | "middle")
            {
                for argument in opaque_arguments(source, end, range.end) {
                    literal.insert(argument.start, argument.end);
                }
            }
            match name {
                "left" => depth += 1,
                "right" | "middle" if depth == 0 => return false,
                "right" => depth -= 1,
                _ => (),
            }
            cursor = end;
        } else {
            if source.as_bytes()[cursor] == b'{' {
                scopes.push(depth);
                depth = 0;
            } else if source.as_bytes()[cursor] == b'}' {
                if depth != 0 {
                    return false;
                }
                depth = scopes.pop().unwrap_or(0);
            }
            cursor += source[cursor..]
                .chars()
                .next()
                .expect("cursor precedes the end of the source range")
                .len_utf8();
        }
    }
    depth == 0
}

struct Editor<'document> {
    source: &'document str,
    config: &'document CompiledConfig,
    modes: &'document MathModes,
    protected: &'document [Range<usize>],
    edits: EditPlan<'static>,
    visited: HashSet<(usize, usize)>,
    opaque: BTreeMap<usize, usize>,
    depth: usize,
    limit_hit: bool,
}

impl<'document> Editor<'document> {
    fn new(
        source: &'document str,
        config: &'document CompiledConfig,
        modes: &'document MathModes,
        protected: &'document [Range<usize>],
    ) -> Self {
        Self {
            source,
            config,
            modes,
            protected,
            edits: EditPlan::new(),
            visited: HashSet::new(),
            opaque: BTreeMap::new(),
            depth: 0,
            limit_hit: false,
        }
    }
    fn inside_opaque(&self, at: usize) -> bool {
        self.opaque
            .range(..=at)
            .next_back()
            .is_some_and(|(_, &end)| at < end)
    }

    fn format_region(&mut self, region: &modes::MathRegion) {
        let checkpoint = self.edits.len();
        self.sequence(region.body.clone(), false, Some(region));
        if self.limit_hit {
            self.edits.truncate(checkpoint);
            self.limit_hit = false;
        }
    }

    fn blocked(&self, range: &Range<usize>) -> bool {
        let index = self
            .protected
            .partition_point(|entry| entry.end <= range.start);
        self.protected.get(index).is_some_and(|entry| {
            if range.is_empty() {
                entry.contains(&range.start)
            } else {
                entry.start < range.end && range.start < entry.end
            }
        })
    }

    fn edit(&mut self, range: Range<usize>, value: &str) {
        let authored = &self.source[range.clone()];
        if authored != value
            && self.config.config.math.spacing
            && !(self.config.config.math.wrap == MathWrap::Preserve
                && authored.contains(['\r', '\n']))
            && !self.blocked(&range)
            && whitespace(authored)
        {
            let value = match value {
                "" => Cow::Borrowed(""),
                " " => Cow::Borrowed(" "),
                value => Cow::Owned(value.into()),
            };
            self.edits.replace(range, value);
        }
    }

    fn collapse(&mut self, range: Range<usize>) {
        // Empty intervals and conservative boundary exits contain no gap.
        if range.start >= range.end {
            return;
        }
        let authored = &self.source[range.clone()];
        if !authored.contains(['\r', '\n']) && authored.contains("  ") {
            let mut output = String::with_capacity(authored.len());
            let mut space = false;
            for character in authored.chars() {
                if character != ' ' || !space {
                    output.push(character);
                }
                space = character == ' ';
            }
            self.edit(range, &output);
        }
    }

    fn group(&mut self, range: Range<usize>, script: bool) {
        let mut body = range.start + 1..range.end - 1;
        let original_body = (body.start, body.end);
        // TeX comments retain the newline separating them from closing braces.
        if self.source.as_bytes()[range.start] == b'{'
            && !contains_math_comment(&self.source[body.clone()])
        {
            let text = &self.source[body.clone()];
            let first = text.len() - text.trim_start_matches(char::is_whitespace).len();
            let mut last = text.trim_end_matches(char::is_whitespace).len();
            // A control space is a complete TeX token. Trimming its whitespace
            // would turn the escape into a different command or consume the
            // closing brace during the recursive scan.
            if last < text.len()
                && text[..last]
                    .bytes()
                    .rev()
                    .take_while(|&byte| byte == b'\\')
                    .count()
                    % 2
                    == 1
            {
                let whitespace = text[last..].chars().next().expect("trailing whitespace");
                last += whitespace.len_utf8();
                if whitespace == '\r' && text.as_bytes().get(last) == Some(&b'\n') {
                    last += 1;
                }
            }
            if first <= last {
                self.edit(body.start..body.start + first, "");
                self.edit(body.start + last..body.end, "");
                body = body.start + first..body.start + last;
            } else {
                self.edit(body.clone(), "");
                body.end = body.start;
            }
        }
        self.sequence(body, script, None);
        self.visited.insert(original_body);
    }

    fn atom(&mut self, cursor: usize, end: usize, script: bool) -> Atom {
        // Both nested groups and chains of unbraced scripts recurse here.
        if self.depth >= 64 {
            self.limit_hit = true;
            return Atom {
                range: cursor..end,
                class: MathClass::Ord,
                delimiter: None,
                command: false,
                unary: false,
                barrier: true,
            };
        }
        self.depth += 1;
        let atom = self.atom_inner(cursor, end, script);
        self.depth -= 1;
        atom
    }

    fn read_scripts(&mut self, range: &mut Range<usize>, end: usize) {
        loop {
            let marker = skip_space(self.source, range.end, end);
            if marker >= end {
                break;
            }
            if !matches!(self.source.as_bytes().get(marker), Some(b'_' | b'^')) {
                break;
            }
            let argument = skip_space(self.source, marker + 1, end);
            if argument >= end {
                break;
            }
            self.edit(range.end..marker, "");
            self.edit(marker + 1..argument, "");
            let value = self.atom(argument, end, true);
            if value.range.end <= argument {
                break;
            }
            range.end = value.range.end;
        }
    }
    fn atom_inner(&mut self, cursor: usize, end: usize, script: bool) -> Atom {
        let character = self.source[cursor..]
            .chars()
            .next()
            .expect("cursor precedes the end of the source range");
        let mut range = cursor..cursor + character.len_utf8();
        let mut info = symbols::character_info(character);
        let mut command = false;
        let mut barrier = matches!(character, '%' | '&');
        let protected_index = self.protected.partition_point(|entry| entry.end <= cursor);
        if let Some(protected) = self
            .protected
            .get(protected_index)
            .filter(|entry| entry.start <= cursor)
        {
            range.end = protected.end.min(end);
            barrier = true;
        } else if character == '%' {
            range.end = self.source[cursor..end]
                .find('\n')
                .map_or(end, |offset| cursor + offset);
        } else if character == '{' {
            if let Some(closing) = syntax::balanced_end(self.source, cursor, b'{', b'}')
                .filter(|closing| *closing <= end)
            {
                range.end = closing;
                self.group(range.clone(), script);
                info = symbols::MathAtomInfo::default();
            }
        } else if let Some((name, command_end)) = command_at(self.source, cursor) {
            if command_end > end {
                return Atom {
                    range: cursor..end,
                    class: info.class,
                    delimiter: None,
                    command: true,
                    unary: false,
                    barrier: true,
                };
            }
            command = true;
            range.end = command_end;
            let name = name.trim_end_matches('*');
            info = symbols::command_info(name);
            if name == "Join" && self.modes.relation_joins.contains(&cursor) {
                info.class = MathClass::Rel;
            }
            barrier = matches!(name, "\\" | "cr" | "crcr" | "tabularnewline")
                && !self.modes.is_overridden(name, cursor)
                && !self.config.config.syntax.commands.contains_key(name);
            if barrier {
                if matches!(name, "\\" | "tabularnewline") {
                    range.end =
                        crate::layout::row_terminator_end(self.source, command_end, end, true);
                }
            } else if let Some(finish) = self.modes.literal_environment_end(cursor, end) {
                range.end = finish;
                barrier = true;
            } else if let Some((region, environment_end)) = self.modes.environment_at(cursor, end) {
                range.end = environment_end;
                self.sequence(region.body.clone(), script, Some(region));
                info.class = MathClass::Inner;
            } else if is_sized_delimiter(name) {
                if !self.read_sized_delimiter(name, command_end, end, &mut range, &mut info) {
                    return Atom {
                        range: cursor..end,
                        class: info.class,
                        delimiter: None,
                        command: true,
                        unary: false,
                        barrier: true,
                    };
                }
            } else {
                self.read_command_operands(name, command_end, end, script, &mut range, &mut info);
            }
        }
        if !barrier {
            self.read_scripts(&mut range, end);
        }
        Atom {
            range,
            class: info.class,
            delimiter: info.delimiter,
            command,
            unary: false,
            barrier,
        }
    }

    fn read_command_operands(
        &mut self,
        name: &str,
        command_end: usize,
        end: usize,
        script: bool,
        range: &mut Range<usize>,
        info: &mut symbols::MathAtomInfo,
    ) {
        let cursor = range.start;
        let overridden = self.modes.is_overridden(name, cursor)
            || self.config.config.syntax.commands.contains_key(name);
        let signature = (!overridden)
            .then(|| self.modes.signature_at(name, cursor))
            .flatten();
        let input = &self.source[..end];
        let constructed = matches!(name, "csname" | "ifcsname")
            .then(|| {
                syntax::csname_end(input, command_end, command_at)
                    .or_else(|| (!overridden).then_some(end))
            })
            .flatten();
        if let Some(finish) = constructed {
            range.end = finish;
            if name == "csname" {
                for argument in opaque_arguments(input, range.end, end) {
                    range.end = argument.end;
                }
            }
            self.opaque.insert(cursor, range.end);
        } else if !overridden
            && name == "hbox"
            && let Some(finish) = sized_hbox_end(input, command_end)
        {
            range.end = finish;
            self.opaque.insert(cursor, finish);
        } else if let Some(signature) = signature {
            let modes = self.modes;
            for argument in modes
                .arguments_at(self.source, cursor, command_end, end, signature)
                .iter()
            {
                if matches!(argument.domain, b'M' | b'I') {
                    if argument.range.start + 1 == argument.body.start
                        && argument.body.end + 1 == argument.range.end
                    {
                        self.group(argument.range.clone(), script);
                    } else {
                        self.sequence(argument.body.clone(), script, None);
                    }
                } else if argument.domain == b'U' && !self.inside_opaque(argument.range.start) {
                    self.opaque.insert(argument.range.start, argument.range.end);
                }
                range.end = argument.range.end;
            }
            if name == "sqrt" {
                *info = symbols::MathAtomInfo::default();
            }
        } else if overridden || !symbols::known_command(name) {
            for argument in opaque_arguments(self.source, command_end, end) {
                range.end = argument.end;
                if !self.inside_opaque(argument.start) {
                    self.opaque.insert(argument.start, argument.end);
                }
            }
        }
    }
    fn read_sized_delimiter(
        &mut self,
        name: &str,
        command_end: usize,
        end: usize,
        range: &mut Range<usize>,
        info: &mut symbols::MathAtomInfo,
    ) -> bool {
        let delimiter_start = skip_space(self.source, command_end, end);
        if delimiter_start < end {
            let delimiter_end = command_at(self.source, delimiter_start).map_or_else(
                || {
                    delimiter_start
                        + self.source[delimiter_start..]
                            .chars()
                            .next()
                            .expect("delimiter starts before the end of the formula")
                            .len_utf8()
                },
                |(_, end)| end,
            );
            if delimiter_end > end {
                return false;
            }
            self.edit(command_end..delimiter_start, "");
            range.end = delimiter_end;
            info.class = if name.ends_with('l') || name == "left" {
                MathClass::Open
            } else if name.ends_with('r') || name == "right" {
                MathClass::Close
            } else if matches!(name, "big" | "Big" | "bigg" | "Bigg") {
                let token = &self.source[delimiter_start..delimiter_end];
                if matches!(
                    token,
                    "(" | "[" | "\\{" | "\\langle" | "\\lvert" | "\\lVert"
                ) {
                    MathClass::Open
                } else if matches!(
                    token,
                    ")" | "]" | "\\}" | "\\rangle" | "\\rvert" | "\\rVert"
                ) {
                    MathClass::Close
                } else {
                    MathClass::Ord
                }
            } else {
                MathClass::Ord
            };
            info.delimiter = match info.class {
                MathClass::Open => Some(DelimiterRole::Open),
                MathClass::Close => Some(DelimiterRole::Close),
                _ => None,
            };
        }
        true
    }
    fn merge_negated_relations(&self, atoms: &mut Vec<Atom>) {
        let mut read = 0;
        let mut write = 0;
        while read < atoms.len() {
            if read + 1 < atoms.len()
                && &self.source[atoms[read].range.clone()] == "\\not"
                && atoms[read + 1].class == MathClass::Rel
                && whitespace(&self.source[atoms[read].range.end..atoms[read + 1].range.start])
            {
                atoms[read].range.end = atoms[read + 1].range.end;
                atoms[read].class = MathClass::Rel;
                atoms[read].delimiter = None;
                if write != read {
                    atoms.swap(write, read);
                }
                read += 2;
            } else {
                if write != read {
                    atoms.swap(write, read);
                }
                read += 1;
            }
            write += 1;
        }
        atoms.truncate(write);
    }

    fn atoms(&mut self, range: Range<usize>, script: bool, text_cases: bool) -> Vec<Atom> {
        let mut atoms: Vec<Atom> = Vec::new();
        let mut cursor = range.start;
        let mut text_column = false;
        while cursor < range.end {
            if self.source.as_bytes()[cursor].is_ascii_whitespace() {
                cursor += 1;
                continue;
            }
            if text_cases && text_column {
                if self.source[cursor..].starts_with("\\\\") {
                    text_column = false;
                } else {
                    cursor += self.source[cursor..]
                        .chars()
                        .next()
                        .expect("cursor precedes the end of the source range")
                        .len_utf8();
                    continue;
                }
            }
            let current = self.atom(cursor, range.end, script);
            cursor = current.range.end;
            if text_cases && &self.source[current.range.clone()] == "&" {
                text_column = true;
            }
            if let Some(previous) = atoms.last_mut() {
                let left = &self.source[previous.range.clone()];
                let right = &self.source[current.range.clone()];
                if previous.range.end == current.range.start
                    && !previous.command
                    && !current.command
                    && ((previous.class == MathClass::Rel && current.class == MathClass::Rel)
                        || left.chars().all(|character| character == ':')
                            && matches!(right, ":" | "=")
                        || left == "!" && right == "=")
                {
                    previous.range.end = current.range.end;
                    if current.class == MathClass::Rel {
                        previous.class = MathClass::Rel;
                        previous.delimiter = None;
                    }
                    continue;
                }
            }
            atoms.push(current);
        }
        self.merge_negated_relations(&mut atoms);
        let mut previous = MathClass::Rel;
        let mut opener = false;
        let mut previous_end = range.start;
        let mut has_line_sign = false;
        for atom in &mut atoms {
            atom.unary = atom.class == MathClass::Bin
                && (opener
                    || matches!(
                        previous,
                        MathClass::Op | MathClass::Bin | MathClass::Rel | MathClass::Punct
                    ));
            if !atom.unary
                && atom.class == MathClass::Bin
                && self.source[previous_end..atom.range.start].contains('\n')
                && relations::is_sign(&self.source[atom.range.clone()])
            {
                has_line_sign = true;
            }
            previous_end = atom.range.end;
            if matches!(&self.source[atom.range.clone()], "\\quad" | "\\qquad") {
                continue;
            }
            if atom.barrier {
                let text = &self.source[atom.range.clone()];
                let literal_operand = syntax::command_at(text, 0).is_some_and(|(name, after)| {
                    matches!(
                        name.trim_end_matches('*'),
                        "verb" | "lstinline" | "mintinline"
                    ) && syntax::inline_end(text, name, after) == Some(text.len())
                });
                previous = if literal_operand {
                    MathClass::Ord
                } else {
                    MathClass::Rel
                };
                opener = false;
            } else {
                previous = atom.class;
                opener = atom.delimiter == Some(DelimiterRole::Open);
            }
        }
        if has_line_sign {
            relations::mark_authored_signs(self.source, &mut atoms);
        }
        atoms
    }

    fn retained_gaps(&self, atoms: &[Atom]) -> Vec<bool> {
        // A gap has at most one delimiter partner and two slash neighbours.
        // Store (delimiter index + 1) above two slash bits. Zero is the common
        // unconstrained gap, which needs no propagation or text comparisons.
        const SLASH_PREVIOUS: usize = 1;
        const SLASH_NEXT: usize = 2;
        const DELIMITER_SHIFT: usize = 2;
        // Ordinary expressions need no delimiter/slash propagation buffers.
        if atoms.len() < 3
            || !atoms.iter().any(|atom| {
                atom.delimiter == Some(DelimiterRole::Open)
                    || &self.source[atom.range.clone()] == "/"
            })
        {
            return Vec::new();
        }
        let mut gap_links = vec![0usize; atoms.len().saturating_sub(1)];
        let mut keep_gap: Vec<_> = atoms
            .windows(2)
            .map(|pair| {
                let gap = &self.source[pair[0].range.end..pair[1].range.start];
                gap.starts_with(' ') && gap.ends_with(' ') && !gap.contains(['\r', '\n'])
            })
            .collect();
        let mut delimiters = Vec::new();
        for (index, atom) in atoms.iter().enumerate() {
            if atom.delimiter == Some(DelimiterRole::Open) {
                delimiters.push(index);
            } else if atom.delimiter == Some(DelimiterRole::Close)
                && let Some(open) = delimiters.pop()
                && open + 1 < index
            {
                gap_links[open] |= index << DELIMITER_SHIFT;
                gap_links[index - 1] |= (open + 1) << DELIMITER_SHIFT;
            }
            if &self.source[atom.range.clone()] == "/" {
                if index > 0 && index + 1 < atoms.len() {
                    gap_links[index - 1] |= SLASH_NEXT;
                    gap_links[index] |= SLASH_PREVIOUS;
                } else if index > 0 {
                    keep_gap[index - 1] = false;
                } else if index == 0 && index + 1 < atoms.len() {
                    keep_gap[index] = false;
                }
            }
        }
        // A shared gap must satisfy every adjacent slash/delimiter pair. This
        // propagates one-sided compaction through runs such as `a / /b` once.
        let mut removed: Vec<_> = keep_gap
            .iter()
            .enumerate()
            .filter_map(|(index, keep)| (!keep && gap_links[index] != 0).then_some(index))
            .collect();
        while let Some(index) = removed.pop() {
            let links = gap_links[index];
            if links == 0 {
                continue;
            }
            for partner in [
                (links >> DELIMITER_SHIFT).wrapping_sub(1),
                if links & SLASH_PREVIOUS != 0 {
                    index - 1
                } else {
                    usize::MAX
                },
                if links & SLASH_NEXT != 0 {
                    index + 1
                } else {
                    usize::MAX
                },
            ] {
                if keep_gap.get(partner).copied() == Some(true) {
                    keep_gap[partner] = false;
                    removed.push(partner);
                }
            }
        }
        for (keep, links) in keep_gap.iter_mut().zip(gap_links) {
            *keep &= links != 0;
        }
        keep_gap
    }

    fn sequence(&mut self, range: Range<usize>, script: bool, region: Option<&modes::MathRegion>) {
        if self.inside_opaque(range.start) || !self.visited.insert((range.start, range.end)) {
            return;
        }
        let atoms = self.atoms(range.clone(), script, region.is_some_and(|r| r.text_cases));
        if let Some(first) = atoms.first() {
            self.collapse(range.start..first.range.start);
        }
        if let Some(last) = atoms.last() {
            self.collapse(last.range.end..range.end);
        }
        let retained = self.retained_gaps(&atoms);
        for (index, pair) in atoms.windows(2).enumerate() {
            let left = &pair[0];
            let right = &pair[1];
            let gap = left.range.end..right.range.start;
            let authored = &self.source[gap.clone()];
            if left.barrier || right.barrier || !whitespace(authored) {
                continue;
            }
            let left_text = &self.source[left.range.clone()];
            let right_text = &self.source[right.range.clone()];
            if region.is_some_and(|r| r.align_annotations)
                && authored.contains("  ")
                && let Some(first) = crate::alignment::annotation_name(left_text)
                && let Some(second) = crate::alignment::annotation_name(right_text)
                && [(first, left.range.start), (second, right.range.start)]
                    .iter()
                    .all(|&(name, pos)| {
                        let base = name.trim_end_matches('*');
                        !self.modes.is_overridden(base, pos)
                            && !self.config.config.syntax.commands.contains_key(base)
                    })
            {
                continue;
            }
            if retained.get(index).copied().unwrap_or(false) {
                self.collapse(gap);
                continue;
            }
            if left_text == "/" || right_text == "/" {
                self.edit(gap, "");
                continue;
            }
            if left.delimiter == Some(DelimiterRole::Open)
                || right.delimiter == Some(DelimiterRole::Close)
            {
                if !authored.contains(['\r', '\n']) {
                    self.edit(
                        gap,
                        if control_word_seam(left_text, right_text)
                            || left.delimiter == Some(DelimiterRole::Open)
                                && sized_delimiter(left_text)
                            || right.delimiter == Some(DelimiterRole::Close)
                                && sized_delimiter(right_text)
                        {
                            " "
                        } else {
                            ""
                        },
                    );
                }
                continue;
            }
            let left_operator = matches!(left.class, MathClass::Bin | MathClass::Rel);
            let right_operator = matches!(right.class, MathClass::Bin | MathClass::Rel);
            if script && (left_operator && left.command || right_operator && right.command) {
                self.collapse(gap);
                continue;
            }
            if left.unary
                && matches!(left_text, "+" | "-")
                && region.is_some_and(|r| r.continuation_signs)
                && !authored.is_empty()
                && authored.bytes().all(|b| matches!(b, b' ' | b'\t'))
            {
                // An empty first cell after a row break signals a continuation.
                let mut preceding = atoms[..index].iter().rev();
                let cell = preceding
                    .find(|a| !matches!(&self.source[a.range.clone()], "\\quad" | "\\qquad"));
                if cell.is_some_and(|a| &self.source[a.range.clone()] == "&")
                    && preceding.next().is_some_and(|a| {
                        a.barrier
                            && a.command
                            && command_at(self.source, a.range.start).is_some_and(|(name, _)| {
                                matches!(
                                    name.trim_end_matches('*'),
                                    "\\" | "cr" | "crcr" | "tabularnewline"
                                )
                            })
                    })
                {
                    self.edit(gap, " ");
                    continue;
                }
            }
            if script && (left_operator || right_operator) || left.unary {
                if control_word_seam(left_text, right_text) {
                    self.collapse(gap);
                } else {
                    self.edit(gap, "");
                }
            } else if (left_operator && !left.unary || right_operator && !right.unary)
                && !authored.contains(['\r', '\n'])
            {
                self.edit(gap, " ");
            } else {
                self.collapse(gap);
            }
        }
    }

    fn finish(self, original: &str) -> Cow<'_, str> {
        self.edits
            .apply_borrowing_with_last_start_wins(original)
            .expect("math edits are valid source ranges")
    }

    fn finish_mapped(self, original: &str) -> (String, PositionMap) {
        let (output, mappings) = self
            .edits
            .apply_with_last_start_wins_and_mappings(original)
            .expect("math edits are valid source ranges");
        let edits = mappings
            .into_iter()
            .map(|(source, output)| (source, output.end))
            .collect();
        (output, PositionMap { edits })
    }
}

fn control_word_seam(left: &str, right: &str) -> bool {
    left.rfind('\\').is_some_and(|start| {
        left[start + 1..]
            .chars()
            .all(|character| character.is_ascii_alphabetic() || character == '@')
            && start + 1 < left.len()
    }) && right
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphabetic)
}

struct BreakLayout<'layout> {
    final_width: usize,
    prefix: &'layout str,
    unit: &'layout str,
    ending: &'layout str,
    unit_width: usize,
    line_width: usize,
    spacing: bool,
    priority: &'layout [MathBreakKind],
}

pub(crate) fn break_alignment_cell(
    text: &str,
    config: &CompiledConfig,
    column: usize,
    columns: usize,
    tail: usize,
    ending: &str,
) -> Option<String> {
    let modes = MathModes::default();
    let range = 0..text.len();
    if !valid_sized_delimiters(text, &range, &modes) {
        return None;
    }
    let mut editor = Editor::new(text, config, &modes, &[]);
    let atoms = editor.atoms(range, false, false);
    if editor.limit_hit || atoms.iter().any(|atom| atom.barrier) {
        return None;
    }
    let priority = &config.config.math.break_priority;
    let (candidates, _) = break_candidates(text, &atoms, priority);
    let indent = " ".repeat(column);
    let layout = BreakLayout {
        final_width: columns.saturating_sub(tail),
        prefix: "",
        unit: &indent,
        ending,
        unit_width: column,
        line_width: columns,
        spacing: false,
        priority,
    };
    let mut result = plan_breaks(text, &atoms, &candidates, &layout)?;
    result.drain(..column);
    Some(result)
}

fn break_displays<'s>(
    source: &'s str,
    kind: FileKind,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<Cow<'s, str>, FormatError> {
    let mut protected = math_protection(source, config, parsing)?;
    if kind == FileKind::Ins {
        protected.extend(docstrip::preamble_ranges(source, &protected));
        protected = code_layout::merged(protected);
    }
    let modes = MathModes::build(source, config, &protected, parsing)?;
    layout_displays(source, config, &modes, &protected)
}

fn is_sized_delimiter(name: &str) -> bool {
    matches!(
        name,
        "left"
            | "right"
            | "middle"
            | "big"
            | "Big"
            | "bigg"
            | "Bigg"
            | "bigm"
            | "Bigm"
            | "biggm"
            | "Biggm"
            | "bigl"
            | "bigr"
            | "Bigl"
            | "Bigr"
            | "biggl"
            | "biggr"
            | "Biggl"
            | "Biggr"
    )
}
fn single_line_display(
    source: &str,
    region: &modes::MathRegion,
    layout: &BreakLayout,
    editor: &mut Editor,
) -> Option<String> {
    if !valid_sized_delimiters(source, &region.body, editor.modes) {
        return None;
    }
    let atoms = editor.atoms(region.body.clone(), false, false);
    if std::mem::take(&mut editor.limit_hit) {
        return None;
    }
    if let Some((first, last)) = atoms.first().zip(atoms.last())
        && let Some(flat) = flat_piece(source, &atoms, &(first.range.start..last.range.end))
    {
        let leading = &source[region.body.start..first.range.start];
        let trailing = &source[last.range.end..region.body.end];
        let mut replacement = String::new();
        if leading.contains('\n') {
            replacement.push_str(layout.ending);
            replacement.push_str(layout.prefix);
            replacement.push_str(layout.unit);
        } else {
            replacement.push_str(leading);
        }
        replacement.push_str(&flat);
        if trailing.contains('\n') {
            replacement.push_str(layout.ending);
            replacement.push_str(layout.prefix);
        } else {
            replacement.push_str(trailing);
        }
        if replacement != source[region.body.clone()] {
            return Some(replacement);
        }
    }
    None
}
fn display_overflows(body: &str, first_prefix: &str, columns: usize) -> bool {
    body.lines().enumerate().any(|(index, line)| {
        UnicodeWidthStr::width(line)
            + if index == 0 {
                UnicodeWidthStr::width(first_prefix)
            } else {
                0
            }
            > columns
    })
}
fn layout_displays<'s>(
    source: &'s str,
    config: &CompiledConfig,
    modes: &MathModes,
    protected: &[Range<usize>],
) -> Result<Cow<'s, str>, FormatError> {
    if config.config.math.wrap == MathWrap::Preserve {
        return Ok(Cow::Borrowed(source));
    }
    let mut editor = Editor::new(source, config, modes, protected);
    let mut replacements = Vec::new();
    let ending = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    for region in &modes.regions {
        let Some(opening) = region.display else {
            continue;
        };
        if editor.inside_opaque(opening.start) {
            continue;
        }
        let body = &source[region.body.clone()];
        if contains_math_comment(body) || body.contains("\\\\") || overlaps(protected, &region.body)
        {
            continue;
        }
        let line_start = syntax::line_start(source, opening.start);
        let prefix = &source[line_start..opening.start];
        if !prefix
            .chars()
            .all(|character| matches!(character, ' ' | '\t'))
        {
            continue;
        }
        let prefix_width = indent_width(prefix, config.config.indent.width);
        let columns = config.config.wrap.columns;
        let line_width = columns.saturating_sub(prefix_width).max(1);
        let category = if matches!(opening.name, "$$" | "displayMath") {
            "special"
        } else {
            "environment"
        };
        let unit = config.config.indent.unit(category, opening.name);
        let unit_width = indent_width(&unit, config.config.indent.width);
        let layout = BreakLayout {
            final_width: line_width,
            prefix,
            unit: &unit,
            ending,
            unit_width,
            line_width,
            spacing: config.config.math.spacing,
            priority: &config.config.math.break_priority,
        };
        if config.config.math.wrap == MathWrap::SingleLine {
            if let Some(replacement) = single_line_display(source, region, &layout, &mut editor) {
                replacements.push((region.body.clone(), replacement));
            }
            continue;
        }
        let overflows = display_overflows(body, &source[line_start..region.body.start], columns);
        if !overflows && flat_display_width(body) + unit_width <= line_width {
            continue;
        }
        if !valid_sized_delimiters(source, &region.body, modes) {
            continue;
        }
        let atoms = editor.atoms(region.body.clone(), false, false);
        if std::mem::take(&mut editor.limit_hit) {
            continue;
        }
        let (candidates, relations) = break_candidates(source, &atoms, layout.priority);
        let lines = (relations >= 2)
            .then(|| relations::layout(source, &atoms, &candidates, &layout))
            .flatten()
            .or_else(|| plan_breaks(source, &atoms, &candidates, &layout));
        if let Some(lines) = lines
            && let replacement = format!("{ending}{lines}{ending}{prefix}")
            && replacement != body
        {
            replacements.push((region.body.clone(), replacement));
        }
    }
    let mut edits = EditPlan::new();
    let mut cursor = 0;
    for (range, replacement) in replacements {
        if range.start < cursor {
            continue;
        }
        edits.replace(range.clone(), replacement);
        cursor = range.end;
    }
    edits.apply_borrowing(source)
}

fn indent_width(text: &str, tab_width: usize) -> usize {
    text.chars()
        .map(|character| if character == '\t' { tab_width } else { 1 })
        .sum()
}

fn flat_display_width(body: &str) -> usize {
    body.lines()
        .enumerate()
        .map(|(index, line)| UnicodeWidthStr::width(line.trim()) + usize::from(index > 0))
        .sum()
}

fn break_candidates(
    source: &str,
    atoms: &[Atom],
    priority: &[MathBreakKind],
) -> (Vec<bool>, usize) {
    let mut candidates = Vec::with_capacity(atoms.len());
    let mut relations = 0;
    let mut depth = 0usize;
    let mut conditional = false;
    for atom in atoms {
        let text = &source[atom.range.clone()];
        let candidate = !atom.barrier
            && depth == 0
            && (atom.class == MathClass::Bin && !atom.unary
                || atom.class == MathClass::Rel && !conditional)
            && text != "\\mid"
            && (text != "\\cdot" || priority.contains(&MathBreakKind::Multiplicative));
        candidates.push(candidate);
        relations += usize::from(candidate && atom.class == MathClass::Rel);
        if text == "\\mid" && depth == 0 {
            conditional = true;
        }
        match atom.delimiter {
            Some(DelimiterRole::Open) => depth += 1,
            Some(DelimiterRole::Close) => depth = depth.saturating_sub(1),
            _ => (),
        }
    }
    (candidates, relations)
}

struct BreakPieces<'layout> {
    source: &'layout str,
    atoms: &'layout [Atom],
    layout: &'layout BreakLayout<'layout>,
    pieces: Vec<Range<usize>>,
    first_relation: Option<&'layout Atom>,
    relation_indent: usize,
    rhs_indent: usize,
}
impl<'layout> BreakPieces<'layout> {
    fn plan(
        source: &'layout str,
        atoms: &'layout [Atom],
        candidates: &[bool],
        layout: &'layout BreakLayout<'layout>,
    ) -> Option<Self> {
        let first = atoms.first()?;
        let last = atoms.last()?;
        let mut pieces = Vec::new();
        let mut start = first.range.start;
        let mut preceding_end = start;
        let mut first_relation = None;
        for (atom, &candidate) in atoms.iter().zip(candidates) {
            if candidate && atom.class == MathClass::Rel && first_relation.is_none() {
                first_relation = Some(atom);
            }
            if candidate
                && atom.range.start > start
                && !source[..preceding_end].ends_with("\\ ")
                && !source[..preceding_end].ends_with("\\\t")
            {
                pieces.push(start..preceding_end);
                start = atom.range.start;
            }
            preceding_end = atom.range.end;
        }
        pieces.push(start..last.range.end);
        if pieces.len() < 2 {
            return None;
        }
        let rhs_indent = first_relation
            .and_then(|relation| {
                flat_piece(source, atoms, &(first.range.start..relation.range.end))
                    .map(|text| layout.unit_width + UnicodeWidthStr::width(text.as_str()) + 1)
            })
            .unwrap_or(layout.unit_width);
        let relation_indent = first_relation
            .and_then(|relation| {
                flat_piece(source, atoms, &(first.range.start..relation.range.start))
                    .map(|text| layout.unit_width + UnicodeWidthStr::width(text.as_str()))
            })
            .unwrap_or(layout.unit_width);
        Some(Self {
            source,
            atoms,
            layout,
            pieces,
            first_relation,
            relation_indent,
            rhs_indent,
        })
    }
    fn gap_before(&self, index: usize) -> &str {
        let authored = &self.source[self.pieces[index - 1].end..self.pieces[index].start];
        if self.layout.spacing || authored.contains(['\r', '\n']) {
            " "
        } else {
            authored
        }
    }
    fn atom_at(&self, index: usize) -> &Atom {
        let index = self
            .atoms
            .partition_point(|atom| atom.range.start < self.pieces[index].start);
        &self.atoms[index]
    }
    fn update_rhs(&self, index: usize, column: usize, text: &str, rhs_indent: &mut usize) {
        if let Some(relation) = self
            .first_relation
            .filter(|rel| rel.range.start == self.pieces[index].start)
        {
            let rest = &text[relation.range.len()..];
            let rhs = text.len() - rest.trim_start().len();
            *rhs_indent = column + UnicodeWidthStr::width(&text[..rhs]);
        }
    }
    fn indent_at(&self, index: usize, piece_width: usize, rhs_indent: usize) -> usize {
        let preferred = if self.atom_at(index).class == MathClass::Rel {
            self.relation_indent
        } else {
            rhs_indent
        };
        let limit = if index + 1 == self.pieces.len() {
            self.layout.final_width
        } else {
            self.layout.line_width
        };
        if preferred + piece_width <= limit {
            preferred
        } else {
            self.layout.unit_width
        }
    }
    fn ranked(&self) -> Option<String> {
        let Self {
            source,
            atoms,
            layout,
            pieces,
            ..
        } = self;
        let mut rhs_indent = self.rhs_indent;
        let ending = layout.ending;
        let mut output = format!("{}{}", layout.prefix, layout.unit);
        let mut ranked = vec![Vec::new(); layout.priority.len()];
        let mut rendered = Vec::with_capacity(pieces.len());
        let mut ends = Vec::with_capacity(pieces.len());
        let mut column = 0;
        for (index, range) in pieces.iter().enumerate() {
            let gap = if index == 0 {
                ""
            } else {
                self.gap_before(index)
            };
            column += UnicodeWidthStr::width(gap);
            let text = flat_piece(source, atoms, range)?;
            let width = UnicodeWidthStr::width(text.as_str());
            rendered.push((text, width, column, gap));
            column += width;
            ends.push(
                column
                    + if index + 1 == pieces.len() {
                        layout.line_width - layout.final_width
                    } else {
                        0
                    },
            );
            if index > 0 {
                let kind = break_kind(source, self.atom_at(index));
                if let Some(rank) = layout.priority.iter().position(|&entry| entry == kind) {
                    ranked[rank].push(index);
                }
            }
        }
        let mut start = 0;
        while start < rendered.len() {
            let (_, width, column, _) = &rendered[start];
            let indent = if start == 0 {
                layout.unit_width
            } else {
                self.indent_at(start, *width, rhs_indent)
            };
            let limit = column + layout.line_width.saturating_sub(indent);
            let farthest = ends.partition_point(|&end| end <= limit).max(start + 1);
            // Find the latest acceptable position in each class by searching its
            // own index. A short preferred line does not repeatedly scan its tail.
            let stop = if farthest == rendered.len() {
                farthest
            } else {
                ranked
                    .iter()
                    .find_map(|positions| {
                        let count = positions.partition_point(|&position| position <= farthest);
                        count
                            .checked_sub(1)
                            .map(|last| positions[last])
                            .filter(|&position| position > start)
                    })
                    .unwrap_or(farthest)
            };
            if start > 0 {
                output.push_str(ending);
                output.push_str(layout.prefix);
                output.push_str(layout.unit);
                output.push_str(&" ".repeat(indent.saturating_sub(layout.unit_width)));
            }
            for (index, (text, _, offset, gap)) in rendered[start..stop].iter().enumerate() {
                if index > 0 {
                    output.push_str(gap);
                }
                output.push_str(text);
                self.update_rhs(
                    start + index,
                    indent + offset - column,
                    text,
                    &mut rhs_indent,
                );
            }
            start = stop;
        }
        Some(output)
    }
    fn sequential(&self) -> Option<String> {
        let Self {
            source,
            atoms,
            layout,
            pieces,
            ..
        } = self;
        let mut rhs_indent = self.rhs_indent;
        let ending = layout.ending;
        let mut output = format!("{}{}", layout.prefix, layout.unit);
        let mut width = layout.unit_width;
        for (index, range) in pieces.iter().enumerate() {
            let text = flat_piece(source, atoms, range)?;
            let piece_width = UnicodeWidthStr::width(text.as_str());
            if index > 0 {
                let gap = self.gap_before(index);
                let gap_width = UnicodeWidthStr::width(gap);
                let limit = if index + 1 == pieces.len() {
                    layout.final_width
                } else {
                    layout.line_width
                };
                if width + gap_width + piece_width <= limit {
                    output.push_str(gap);
                    width += gap_width;
                } else {
                    let indent = self.indent_at(index, piece_width, rhs_indent);
                    output.push_str(ending);
                    output.push_str(layout.prefix);
                    output.push_str(layout.unit);
                    output.push_str(&" ".repeat(indent.saturating_sub(layout.unit_width)));
                    width = indent;
                }
            }
            self.update_rhs(index, width, &text, &mut rhs_indent);
            output.push_str(&text);
            width += piece_width;
        }
        Some(output)
    }
}
fn plan_breaks(
    source: &str,
    atoms: &[Atom],
    candidates: &[bool],
    layout: &BreakLayout<'_>,
) -> Option<String> {
    if let Some(result) = balanced::layout(source, atoms, candidates, layout) {
        return Some(result);
    }
    let plan = BreakPieces::plan(source, atoms, candidates, layout)?;
    if layout.priority.is_empty() {
        plan.sequential()
    } else {
        plan.ranked()
    }
}

fn break_kind(source: &str, atom: &Atom) -> MathBreakKind {
    if atom.class == MathClass::Rel {
        MathBreakKind::Relation
    } else {
        match &source[atom.range.clone()] {
            "+" | "-" | "−" | "±" | "∓" | "\\pm" | "\\mp" => MathBreakKind::Additive,
            "/" | "*" | "×" | "÷" | "·" | "\\cdot" | "\\times" | "\\div" => {
                MathBreakKind::Multiplicative
            }
            _ => MathBreakKind::Binary,
        }
    }
}

fn flat_piece(source: &str, atoms: &[Atom], range: &Range<usize>) -> Option<String> {
    let mut output = String::new();
    let mut cursor = range.start;
    let first = atoms.partition_point(|atom| atom.range.start < range.start);
    let mut previous: Option<&Atom> = None;
    for atom in atoms[first..]
        .iter()
        .take_while(|atom| atom.range.start <= range.end)
        .filter(|atom| atom.range.end <= range.end)
    {
        let text = &source[atom.range.clone()];
        if text.contains(['\r', '\n']) {
            return None;
        }
        let gap = &source[cursor..atom.range.start];
        if gap.contains(['\r', '\n']) {
            let delimiter_gap = atom.delimiter == Some(DelimiterRole::Close)
                || previous.is_some_and(|left| left.delimiter == Some(DelimiterRole::Open));
            if !delimiter_gap
                || atom.delimiter == Some(DelimiterRole::Close) && sized_delimiter(text)
                || previous.is_some_and(|left| {
                    let left_text = &source[left.range.clone()];
                    control_word_seam(left_text, text)
                        || left.delimiter == Some(DelimiterRole::Open) && sized_delimiter(left_text)
                })
            {
                output.push(' ');
            }
        } else {
            output.push_str(gap);
        }
        output.push_str(text);
        cursor = atom.range.end;
        previous = Some(atom);
    }
    let tail = &source[cursor..range.end];
    if tail.contains(['\r', '\n']) {
        output.push(' ');
    } else {
        output.push_str(tail);
    }
    Some(output)
}

fn sized_delimiter(text: &str) -> bool {
    command_at(text, 0).is_some_and(|(name, _)| matches!(name, "big" | "Big" | "bigg" | "Bigg"))
}
