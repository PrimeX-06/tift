//! Shared argument boundaries for built-in compact and xparse signatures.

use crate::syntax::{self, xparse};
use std::ops::Range;

pub mod parameters;

pub fn mandatory_argument_end(
    source: &str,
    start: usize,
    extra_terminators: &[u8],
    group_end: impl FnOnce() -> Option<usize>,
) -> Option<usize> {
    match *source.as_bytes().get(start)? {
        b'{' => group_end(),
        b'\\' => syntax::command_at(source, start)
            .map(|(name, end)| end - usize::from(name.len() > 1 && name.ends_with('*'))),
        byte if byte == b'}' || extra_terminators.contains(&byte) => None,
        _ => source[start..]
            .chars()
            .next()
            .map(|character| start + character.len_utf8()),
    }
}

pub fn simple_mandatory_end(source: &str, start: usize, extra_terminators: &[u8]) -> Option<usize> {
    mandatory_argument_end(source, start, extra_terminators, || {
        syntax::balanced_end(source, start, b'{', b'}')
    })
}

pub fn optional_bracket_end(source: &str, start: usize, absent: usize) -> Option<usize> {
    if source.as_bytes().get(start) == Some(&b'[') {
        syntax::balanced_end(source, start, b'[', b']')
    } else {
        Some(absent)
    }
}

pub fn fixed_reader_signature(name: &str) -> Option<&'static str> {
    Some(match name {
        "documentclass"
        | "usepackage"
        | "RequirePackage"
        | "LoadClass"
        | "LoadClassWithOptions"
        | "RequirePackageWithOptions" => "omo",
        "NeedsTeXFormat" | "ProvidesClass" | "ProvidesPackage" | "ProvidesFile" => "mo",
        "PassOptionsToPackage"
        | "PassOptionsToClass"
        | "setcounter"
        | "addtocounter"
        | "acroifusedT"
        | "acroifusedF"
        | "iffree" => "mm",
        "input" | "include" | "SetupKeyvalOptions" | "uppercase" | "lowercase" | "expanded"
        | "precattl_exec:n" | "linespread" | "graphicspath" => "m",
        "IfTranslation" | "vpagerefcompare" => "mmmm",
        "InputIfFileExists"
        | "ifcurrentlanguage"
        | "ifcurrentbaselanguage"
        | "ifcurrentlang"
        | "ifcurrentbaselang"
        | "ifglsentryexists"
        | "ifglsused"
        | "acroifusedTF"
        | "vpagerefnearby" => "mmm",
        _ => return None,
    })
}

pub fn braced_reader_end(source: &str, end: usize, signature: &str) -> Option<usize> {
    braced_read(source, end, signature.bytes()).map(|read| read.end)
}

pub(super) struct BracedRead {
    end: usize,
    pub(super) awaiting_optional: bool,
}

pub(super) fn braced_read(
    source: &str,
    end: usize,
    slots: impl Iterator<Item = u8>,
) -> Option<BracedRead> {
    let mut cursor = end;
    let mut awaiting_optional = false;
    for slot in slots {
        let start = crate::trivia::skip(source, cursor);
        if slot == b'o' {
            awaiting_optional = start == source.len();
            if source.as_bytes().get(start) == Some(&b'[') {
                cursor = syntax::balanced_end(source, start, b'[', b']')?;
            }
        } else {
            cursor = syntax::balanced_end(source, start, b'{', b'}')?;
        }
    }
    Some(BracedRead {
        end: cursor,
        awaiting_optional,
    })
}

/// A literal pgffor loop binds each slash-separated control sequence until the
/// end of its braced body. Unknown list/body syntax supplies no inferred scope.
pub struct ForeachBinding<'a> {
    pub names: Vec<&'a str>,
    pub end: usize,
}

/// Reads the bound control sequences and the end of a literal braced loop body.
pub fn foreach_binding(
    source: &str,
    end: usize,
    group_end: impl FnOnce(usize) -> Option<usize>,
) -> Option<ForeachBinding<'_>> {
    match foreach_read(source, end, group_end)? {
        ForeachRead::Braced(binding) => Some(binding),
        ForeachRead::Unbraced => None,
    }
}

pub enum ForeachRead<'a> {
    Braced(ForeachBinding<'a>),
    Unbraced,
}

pub fn foreach_read(
    source: &str,
    end: usize,
    group_end: impl FnOnce(usize) -> Option<usize>,
) -> Option<ForeachRead<'_>> {
    let mut cursor = crate::trivia::skip(source, end);
    let mut names = Vec::new();
    loop {
        let (name, finish) = syntax::command_at(source, cursor)?;
        if name.ends_with('*') || name.is_empty() {
            return None;
        }
        names.push(name);
        cursor = crate::trivia::skip(source, finish);
        if source.as_bytes().get(cursor) != Some(&b'/') {
            break;
        }
        cursor = crate::trivia::skip(source, cursor + 1);
    }
    if source.as_bytes().get(cursor) == Some(&b'[') {
        cursor = crate::trivia::skip(source, syntax::balanced_end(source, cursor, b'[', b']')?);
    }
    if !source[cursor..].starts_with("in")
        || source
            .as_bytes()
            .get(cursor + 2)
            .is_some_and(u8::is_ascii_alphabetic)
    {
        return None;
    }
    cursor = crate::trivia::skip(source, cursor + 2);
    cursor = crate::trivia::skip(source, syntax::balanced_end(source, cursor, b'{', b'}')?);
    if *source.as_bytes().get(cursor)? != b'{' {
        return Some(ForeachRead::Unbraced);
    }
    let end = group_end(cursor)?;
    Some(ForeachRead::Braced(ForeachBinding { names, end }))
}

/// Literal argument grammars at the scanner's current TeX scope. An unknown
/// declaration shadows an earlier grammar until its defining scope closes.
#[derive(Clone, Default)]
pub(super) struct SignatureBindings {
    depth: usize,
    scopes: Vec<SignatureScope>,
    names: [crate::name_filter::NameFilter; 2],
    values: [SignatureTable; 2],
}

type SignatureTable = super::reader_state::BindingPages<Vec<ScopedSignature>>;

#[derive(Clone)]
struct SignatureScope {
    depth: usize,
    names: std::collections::HashSet<(usize, String)>,
}

#[derive(Clone)]
struct ScopedSignature {
    depth: usize,
    starts_verbatim: bool,
    binding: Option<BoundSignature>,
    inline_code: Option<crate::packages::code::GeneratedInlineKind>,
    delimited: Option<DelimitedReader>,
    restart: Option<Box<crate::source_model::Replacement>>,
}

#[derive(Clone)]
struct BoundSignature {
    syntax: xparse::Signature,
    math: Option<crate::packages::math::Signature>,
    literal: bool,
    literal_slots: u16,
}

impl SignatureBindings {
    pub(super) const fn enter(&mut self) {
        self.depth += 1;
    }

    pub(super) fn leave(&mut self) {
        if let Some(scope) = self.scopes.pop_if(|scope| scope.depth == self.depth) {
            for (index, name) in scope.names {
                if let Some(values) = self.values[index].get_mut(&name) {
                    if values.last().is_some_and(|value| value.depth == self.depth) {
                        values.pop();
                    }
                    if values.is_empty() {
                        self.values[index].remove(&name);
                    }
                }
            }
        }
        self.depth = self.depth.saturating_sub(1);
    }

    pub(super) fn get(&self, environment: bool, name: &str) -> Option<&xparse::Signature> {
        self.lookup(environment, name)?
            .binding
            .as_ref()
            .map(|binding| &binding.syntax)
    }

    pub(super) fn math_signature(&self, name: &str) -> Option<crate::packages::math::Signature> {
        self.lookup(false, name)?.binding.as_ref()?.math
    }

    pub(super) fn signature_only(&self, name: &str) -> bool {
        self.lookup(false, name).is_some_and(|entry| {
            entry.inline_code.is_none()
                && entry.delimited.is_none()
                && entry.restart.is_none()
                && entry
                    .binding
                    .as_ref()
                    .is_some_and(|binding| binding.math.is_none())
        })
    }

    pub(super) fn literal(&self, name: &str) -> bool {
        self.lookup(false, name)
            .and_then(|value| value.binding.as_ref())
            .is_some_and(|binding| binding.literal)
    }

    pub(super) fn mark_literal(&mut self, name: &str) {
        if let Some(binding) = self.values[0]
            .get_mut(name)
            .and_then(|values| values.last_mut())
            .and_then(|value| value.binding.as_mut())
        {
            binding.literal = true;
        }
    }

    pub(super) fn set_literal(&mut self, name: &str, literal: bool) {
        if let Some(binding) = self.values[0]
            .get_mut(name)
            .and_then(|values| values.last_mut())
            .and_then(|value| value.binding.as_mut())
        {
            binding.literal = literal;
        }
    }

    pub(super) fn mark_literal_slots(&mut self, name: &str, slots: u16) {
        if let Some(binding) = self.values[0]
            .get_mut(name)
            .and_then(|values| values.last_mut())
            .and_then(|value| value.binding.as_mut())
        {
            binding.literal_slots = slots;
        }
    }

    pub(super) fn literal_slots(&self, name: &str) -> u16 {
        self.lookup(false, name)
            .and_then(|value| value.binding.as_ref())
            .map_or(0, |binding| binding.literal_slots)
    }

    pub(super) fn import(&mut self, name: &str, command: &crate::config::ImportedCommand) {
        let signature = command.arguments.as_ref().and_then(|arguments| {
            let signature = arguments.signature.clone().unwrap_or_else(|| {
                format!(
                    "{}{}",
                    if arguments.optional_arguments {
                        "o"
                    } else {
                        ""
                    },
                    "m".repeat(arguments.arguments)
                )
            });
            xparse::Signature::parse(&signature)
        });
        self.assign(false, name, signature, None, command.global);
        if let Some(binding) = self.values[0]
            .get_mut(name)
            .and_then(|values| values.last_mut())
            .and_then(|value| value.binding.as_mut())
        {
            binding.literal = command.literal_arguments;
            binding.literal_slots = command.literal_slots;
        }
    }

    pub(super) fn contains(&self, environment: bool, name: &str) -> bool {
        self.lookup(environment, name).is_some()
    }

    #[inline]
    fn lookup(&self, environment: bool, name: &str) -> Option<&ScopedSignature> {
        let index = usize::from(environment);
        if !self.names[index].may_contain(name) {
            return None;
        }
        self.values[index].get(name)?.last()
    }

    pub(super) fn verb_readers(&self) -> Vec<(String, bool)> {
        let mut active: Vec<_> = self.values[0]
            .iter()
            .filter_map(|(name, stack)| {
                let binding = stack.last()?;
                matches!(binding.delimited, Some(DelimitedReader::CopiedVerb))
                    .then(|| (name.clone(), binding.depth == 0))
            })
            .collect();
        active.sort_unstable();
        active
    }

    pub(super) fn restore_verb_readers(&mut self, active: &[(String, bool)]) {
        for (name, _) in self.verb_readers() {
            if active.binary_search_by(|entry| entry.0.cmp(&name)).is_err() {
                self.assign(false, &name, None, None, false);
            }
        }
        for (name, global) in active {
            self.assign(false, name, None, None, *global);
            self.mark_copied_verb(name);
        }
    }

    pub(super) fn copied_verb(&self, name: &str) -> bool {
        self.lookup(false, name).map_or(name == "verb", |value| {
            matches!(value.delimited, Some(DelimitedReader::CopiedVerb))
        })
    }

    pub(super) fn mark_copied_verb(&mut self, name: &str) {
        if let Some(value) = self.values[0]
            .get_mut(name)
            .and_then(|values| values.last_mut())
        {
            value.delimited = Some(DelimitedReader::CopiedVerb);
        }
    }

    pub(super) fn starts_verbatim(&self, name: &str) -> bool {
        self.lookup(false, name)
            .map_or(name == "verbatim@start", |binding| binding.starts_verbatim)
    }

    pub(super) fn set_verbatim(&mut self, name: &str, active: bool) {
        if let Some(binding) = self.values[0].get_mut(name).and_then(|v| v.last_mut()) {
            binding.starts_verbatim = active;
        }
    }

    pub(super) fn observe_reader(&mut self, name: &str, body: &str) {
        let line_reader = self
            .get(false, name)
            .is_some_and(xparse::Signature::is_empty)
            && super::starts_verbatim(body, |target| self.starts_verbatim(target));
        let Some(binding) = self.values[0].get_mut(name).and_then(|v| v.last_mut()) else {
            return;
        };
        binding.starts_verbatim = line_reader;
        if body.contains(r"\end") || body.trim_start().starts_with('\\') {
            binding.restart = binding
                .binding
                .as_ref()
                .and_then(|b| b.syntax.compact())
                .and_then(|shape| crate::source_model::Replacement::reader_restart(&shape, body))
                .map(Box::new);
        }
        if name == "@sanitize@url"
            && binding
                .binding
                .as_ref()
                .is_some_and(|value| value.syntax.is_empty())
            && let Some(reader) = DelimitedReader::percent_sanitizer(body)
        {
            binding.delimited = Some(reader);
            return;
        }
        if matches!(name, "@href" | "@@href" | "@@startlink")
            && binding
                .binding
                .as_ref()
                .and_then(|value| value.syntax.compact())
                .as_deref()
                == Some("m")
            && matches!(
                (name, body.trim()),
                ("@href", r"\@@startlink{#1}\@@href")
                    | ("@@href", r"\endgroup#1\@@endlink")
                    | ("@@startlink", "")
            )
        {
            binding.delimited = Some(DelimitedReader::HrefContinuation);
            return;
        }
        if !body.contains("##1#")
            && !body.contains(r"\begingroup")
            && !body.contains(r"\expandafter")
            && !body.contains(r"\tokencycle")
            && !body.trim_start().starts_with(r"\verb")
        {
            return;
        }
        let Some(shape) = binding.binding.as_ref().and_then(|b| b.syntax.compact()) else {
            return;
        };
        binding.delimited = DelimitedReader::from_body(body, &shape);
    }

    pub(super) fn restart_meaning(
        &self,
        name: &str,
        outer: bool,
    ) -> Option<&crate::source_model::Replacement> {
        let environment = name.strip_prefix("environment:");
        let values =
            self.values[usize::from(environment.is_some())].get(environment.unwrap_or(name))?;
        let mut entries = values.iter().rev();
        let value = entries.next()?;
        let value = if outer && value.depth == self.depth {
            entries.next()?
        } else {
            value
        };
        Some(
            value
                .restart
                .as_deref()
                .unwrap_or(&crate::source_model::Replacement::Unknown),
        )
    }

    pub(super) fn copy_restart(&self, name: &str) -> Option<Box<crate::source_model::Replacement>> {
        self.values[0].get(name)?.last()?.restart.clone()
    }

    pub(super) fn set_copied_restart(
        &mut self,
        name: &str,
        restart: Option<Box<crate::source_model::Replacement>>,
    ) {
        if let Some(value) = self.values[0]
            .get_mut(name)
            .and_then(|entries| entries.last_mut())
        {
            value.restart = restart;
        }
    }

    pub(super) fn sanitized_href(
        &self,
        source: &str,
        end: usize,
        config: &crate::Config,
    ) -> Option<Range<usize>> {
        if !matches!(
            self.lookup(false, "href")?.delimited,
            Some(DelimitedReader::SanitizedHref)
        ) || self.get(false, "@href")?.compact()? != "m"
            || ["@href", "@sanitize@url", "catcode", "begingroup", "relax"]
                .iter()
                .any(|key| config.syntax.commands.contains_key(*key))
            || ["catcode", "begingroup", "relax"]
                .iter()
                .any(|key| self.contains(false, key))
        {
            return None;
        }
        let DelimitedReader::PercentSanitizer { literal_escape } =
            self.lookup(false, "@sanitize@url")?.delimited.as_ref()?
        else {
            return None;
        };
        let start = super::skip_space(source, end);
        let read = |at| {
            if *literal_escape {
                crate::packages::code::raw_group_end(source, at)
            } else {
                super::literal_group_end(source, at)
            }
        };
        let mut finish = read(start)?;
        if ["@href", "@@href", "@@startlink"].iter().all(|key| {
            !config.syntax.commands.contains_key(*key)
                && matches!(
                    self.lookup(false, key)
                        .and_then(|entry| entry.delimited.as_ref()),
                    Some(DelimitedReader::HrefContinuation)
                )
        }) && let Some(after_text) = read(super::skip_space(source, finish))
        {
            finish = after_text;
        }
        Some(start..finish)
    }

    pub(super) fn delimited_end<'a>(
        &'a self,
        source: &str,
        mut at: usize,
        mut name: &'a str,
        tokcycle_loaded: impl Fn() -> bool,
    ) -> Option<usize> {
        let mut raw = false;
        let mut remaining = self.values[0].len;
        while remaining > 0 {
            let reader = self.lookup(false, name)?.delimited.as_ref()?;
            match reader {
                DelimitedReader::PercentSanitizer { .. }
                | DelimitedReader::SanitizedHref
                | DelimitedReader::HrefContinuation => return None,
                DelimitedReader::CopiedVerb => return super::inline_end(source, "verb", at),
                DelimitedReader::PercentGroupForward(target) => {
                    at = super::skip_trivia(source, at);
                    if source.as_bytes().get(at) == Some(&b'[') {
                        at = syntax::balanced_end(source, at, b'[', b']')?;
                    }
                    name = target;
                    raw = true;
                }
                DelimitedReader::TokenCycleGroup => {
                    if !raw || self.contains(false, "tokencycle") || !tokcycle_loaded() {
                        return None;
                    }
                    at = super::skip_trivia(source, at);
                    if source.as_bytes().get(at) == Some(&b'[') {
                        return None;
                    }
                    return super::literal_group_end(source, at);
                }
                DelimitedReader::Verbatim(delimiter) => {
                    if self.contains(false, "verb") {
                        return None;
                    }
                    return source[at..super::line_end(source, at)]
                        .find(*delimiter)
                        .map(|offset| at + offset + delimiter.len_utf8());
                }
                DelimitedReader::Forward {
                    target,
                    changes_catcodes,
                } => {
                    raw |= changes_catcodes;
                    name = target;
                }
                DelimitedReader::Capture {
                    optional,
                    changes_catcodes,
                } => {
                    if !raw && !changes_catcodes {
                        return None;
                    }
                    at = super::skip_trivia(source, at);
                    if *optional && source.as_bytes().get(at) == Some(&b'[') {
                        at = super::skip_trivia(
                            source,
                            syntax::balanced_end(source, at, b'[', b']')?,
                        );
                    }
                    let delimiter = *source.as_bytes().get(at)?;
                    if !delimiter.is_ascii_punctuation() || b"\\{}%#".contains(&delimiter) {
                        return None;
                    }
                    return source[at + 1..]
                        .find(char::from(delimiter))
                        .map(|i| at + i + 2);
                }
            }
            remaining -= 1;
        }
        None
    }

    pub(super) fn inline_code(
        &self,
        name: &str,
    ) -> Option<crate::packages::code::GeneratedInlineKind> {
        self.lookup(false, name)?.inline_code
    }

    pub(super) fn assign_inline_code(
        &mut self,
        name: &str,
        kind: crate::packages::code::GeneratedInlineKind,
        global: bool,
    ) {
        self.assign(false, name, None, None, global);
        self.values[0]
            .get_mut(name)
            .and_then(|values| values.last_mut())
            .expect("fresh inline declaration")
            .inline_code = Some(kind);
    }

    pub(super) fn assign(
        &mut self,
        environment: bool,
        name: &str,
        signature: Option<xparse::Signature>,
        math: Option<crate::packages::math::Signature>,
        global: bool,
    ) {
        let index = usize::from(environment);
        self.names[index].insert(name);
        let depth = if global { 0 } else { self.depth };
        let values = self.values[index].get_or_insert(name, Vec::new());
        let binding = signature.map(|syntax| BoundSignature {
            syntax,
            math,
            literal: false,
            literal_slots: 0,
        });
        if global {
            values.clear();
        }
        if let Some(value) = values.last_mut().filter(|value| value.depth == depth) {
            value.binding = binding;
            value.starts_verbatim = false;
            value.inline_code = None;
            value.delimited = None;
            value.restart = None;
        } else {
            if values.capacity() == 0 {
                values.reserve_exact(1);
            }
            values.push(ScopedSignature {
                depth,
                starts_verbatim: false,
                binding,
                inline_code: None,
                delimited: None,
                restart: None,
            });
            if depth != 0 {
                if self.scopes.last().is_none_or(|scope| scope.depth != depth) {
                    self.scopes.push(SignatureScope {
                        depth,
                        names: std::collections::HashSet::new(),
                    });
                }
                self.scopes
                    .last_mut()
                    .expect("local argument scope")
                    .names
                    .insert((index, name.to_owned()));
            }
        }
    }
}

/// An outer parameter supplies the final delimiter of a nested TeX reader.
/// Forwarders are resolved at invocation so that later definitions and scopes
/// apply.
#[derive(Clone)]
enum DelimitedReader {
    PercentSanitizer {
        literal_escape: bool,
    },
    SanitizedHref,
    HrefContinuation,
    CopiedVerb,
    PercentGroupForward(String),
    TokenCycleGroup,
    Verbatim(char),
    Forward {
        target: String,
        changes_catcodes: bool,
    },
    Capture {
        optional: bool,
        changes_catcodes: bool,
    },
}

impl DelimitedReader {
    fn percent_sanitizer(body: &str) -> Option<Self> {
        let mut cursor = super::skip_trivia(body, 0);
        let mut percent = false;
        let mut literal_escape = false;
        while let Some(("catcode", end)) = syntax::command_at(body, cursor) {
            let (character, 12, finish) = super::literal_catcode_assignment(body, end, false)?
            else {
                return None;
            };
            match char::from_u32(character)? {
                '%' => percent = true,
                '\\' => literal_escape = true,
                '#' | '$' | '&' | '^' | '_' => (),
                _ => return None,
            }
            cursor = super::skip_trivia(body, finish);
        }
        (percent && matches!(body[cursor..].trim_end(), "" | r"\relax"))
            .then_some(Self::PercentSanitizer { literal_escape })
    }

    fn percent_group_forward(body: &str) -> Option<Self> {
        // An optional setup argument selects local printing options. Require
        // both branches to consist solely of definitions before the common
        // catcode assignment and tail call.
        let mut rest = body
            .trim()
            .strip_prefix(r"\begingroup")?
            .trim_start()
            .strip_prefix(r"\ifx\relax#1\relax")?;
        for terminator in [r"\else", r"\fi"] {
            rest = rest.trim_start();
            while let Some(("def", end)) = syntax::command_at(rest, 0) {
                let (_, after) = syntax::command_at(rest, super::skip_trivia(rest, end))?;
                let finish =
                    syntax::balanced_end(rest, super::skip_trivia(rest, after), b'{', b'}')?;
                rest = rest[finish..].trim_start();
            }
            rest = rest.strip_prefix(terminator)?;
        }
        let ("catcode", end) = syntax::command_at(rest, super::skip_trivia(rest, 0))? else {
            return None;
        };
        let (37, 12, end) = super::literal_catcode_assignment(rest, end, false)? else {
            return None;
        };
        let (target, end) = syntax::command_at(rest, super::skip_trivia(rest, end))?;
        (super::skip_trivia(rest, end) == rest.len())
            .then(|| Self::PercentGroupForward(target.to_owned()))
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Forwarding patterns are tested in precedence order against the same macro body."
    )]
    fn from_body(body: &str, shape: &str) -> Option<Self> {
        if shape == "o" && body.contains(r"\catcode") {
            return Self::percent_group_forward(body);
        }
        if shape == "om" && body.contains(r"\tokencycle") {
            let mut at = super::skip_trivia(body, 0);
            if let Some(("ttfamily", end)) = syntax::command_at(body, at) {
                at = super::skip_trivia(body, end);
            }
            let ("tokencycle", mut at) = syntax::command_at(body, at)? else {
                return None;
            };
            for _ in 0..4 {
                at = syntax::balanced_end(body, super::skip_trivia(body, at), b'{', b'}')?;
            }
            return (body[super::skip_trivia(body, at)..].trim_end()
                == r"#2\endtokencycle\endgroup")
                .then_some(Self::TokenCycleGroup);
        }
        if shape.is_empty() {
            let body = body.trim_start();
            if let Some(("begingroup", end)) = syntax::command_at(body, 0)
                && let Some(("@sanitize@url", end)) =
                    syntax::command_at(body, super::skip_trivia(body, end))
                && body[end..].trim() == r"\@href"
            {
                return Some(Self::SanitizedHref);
            }
            if let Some(("verb" | "verb*", end)) = syntax::command_at(body, 0) {
                let mut rest = body[end..].chars();
                if let Some(delimiter) = rest.next()
                    && delimiter.is_ascii_punctuation()
                    && !matches!(delimiter, '\\' | '{' | '}' | '%' | '#')
                    && rest.as_str().is_empty()
                {
                    return Some(Self::Verbatim(delimiter));
                }
            }
        }
        // Find the terminal control and ignore comments between definition and
        // invocation. Only recognize a scanner actually called in tail position.
        let params = match shape {
            "" => None,
            "m" => Some("##1#1"),
            "om" => Some("##1#2"),
            _ => return None,
        };
        let mut tail = None;
        let mut at = 0;
        let mut grouped = false;
        let mut changes_catcodes = false;
        while at < body.len() {
            at = super::skip_trivia(body, at);
            if at == body.len() {
                break;
            }
            if body.as_bytes()[at] == b'{' {
                at = syntax::balanced_end(body, at, b'{', b'}')?;
                tail = None;
                continue;
            }
            let Some((name, end)) = syntax::command_at(body, at) else {
                at += body[at..].chars().next()?.len_utf8();
                tail = None;
                continue;
            };
            if name.starts_with("if") || matches!(name, "else" | "fi" | "expandafter" if at != 0) {
                return None;
            }
            if let Some(params) = params
                && name == "def"
                && let Some((reader, after)) =
                    syntax::command_at(body, super::skip_trivia(body, end))
                && body[after..].starts_with(params)
                && let Some(group_end) =
                    syntax::balanced_end(body, after + params.len(), b'{', b'}')
                && let Some((invoked, finish)) =
                    syntax::command_at(body, super::skip_trivia(body, group_end))
                && invoked == reader
                && super::skip_trivia(body, finish) == body.len()
            {
                return Some(Self::Capture {
                    optional: shape == "om",
                    changes_catcodes,
                });
            }
            grouped |= name == "begingroup";
            changes_catcodes |= name == "dospecials";
            tail = Some((name, at));
            at = end;
        }
        let (last, start) = tail?;
        if !shape.is_empty() {
            return None;
        }
        if last == "string" {
            let first = super::skip_trivia(body, 0);
            let (op, end) = syntax::command_at(body, first)?;
            let (target, end) = syntax::command_at(body, super::skip_trivia(body, end))?;
            return (op == "expandafter" && super::skip_trivia(body, end) == start).then(|| {
                Self::Forward {
                    target: target.to_owned(),
                    changes_catcodes: false,
                }
            });
        }
        grouped.then(|| Self::Forward {
            target: last.to_owned(),
            changes_catcodes,
        })
    }
}

/// Accept only an uninterrupted sequence of undelimited TeX parameters.
/// Literal suffixes and spaces after a parameter are delimiters.
pub fn undelimited_signature(parameter_text: &str) -> Option<String> {
    undelimited_arity(parameter_text).map(|count| "m".repeat(count))
}

pub(super) fn undelimited_arity(parameter_text: &str) -> Option<usize> {
    let text = parameter_text.trim_start_matches([' ', '\t', '\r', '\n']);
    if text.len() > 18 || !text.len().is_multiple_of(2) {
        return None;
    }
    text.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .zip(b'1'..=b'9')
        .all(|(chunk, digit)| *chunk == [b'#', digit])
        .then_some(text.len() / 2)
}

/// Use established xparse spellings when they preserve the primitive reader.
/// Otherwise keep the original parameter text inside a private signature tag.
pub fn parameter_signature(parameter_text: &str) -> Option<String> {
    parameter_signature_and_count(parameter_text).map(|(signature, _)| signature)
}

/// Count logical parameters, excluding escaped hashes, doubled markers,
/// comments and the terminal hash that introduces an opening brace.
pub fn parameter_signature_and_count(parameter_text: &str) -> Option<(String, usize)> {
    if let Some(signature) = undelimited_signature(parameter_text) {
        let count = signature.len();
        return Some((signature, count));
    }
    let parameters = parameters::Parameters::from_text(parameter_text)?;
    let signature = parameters
        .signature()
        .unwrap_or_else(|| format!("tex{{{parameter_text}}}"));
    Some((signature, parameters.count()))
}

pub(super) fn configured_signature(rule: &crate::config::CommandRule) -> Option<xparse::Signature> {
    if let Some(signature) = &rule.signature {
        return xparse::Signature::parse(signature);
    }
    let count = rule.arguments.filter(|&count| count <= 9)?;
    xparse::Signature::parse(&format!(
        "{}{}",
        if rule.optional_arguments { "o" } else { "" },
        "m".repeat(count)
    ))
}

/// Finds the first argument byte, accounting for a star included in the command token.
pub fn invocation_cursor(source: &str, end: usize, shape: &str) -> usize {
    if source.as_bytes().get(end.wrapping_sub(1)) != Some(&b'*') {
        return end;
    }
    xparse::Signature::parse(shape)
        .map_or(end, |signature| signature.invocation_cursor(source, end))
}

/// Data domains use logical argument slots, including absent optionals and
/// individual embellishments. All providers share the xparse boundary parser.
pub fn domain_ranges(
    source: &str,
    cursor: usize,
    shape: &str,
    domains: &str,
) -> Option<Vec<Range<usize>>> {
    let signature = xparse::Signature::parse(shape)?;
    let cursor = signature.invocation_cursor(source, cursor);
    let mut ranges = Vec::new();
    signature.try_scan(source, cursor..source.len(), |argument, _| {
        if *domains.as_bytes().get(argument.slot)? == b'U' {
            ranges.push(argument.range);
        }
        Some(())
    })?;
    Some(ranges)
}

/// Returns the exclusive end after consuming the operands specified by the signature.
pub fn signature_end(source: &str, cursor: usize, signature: &str) -> Option<usize> {
    if xparse::extended(signature) {
        return xparse::Signature::parse(signature)?.end(source, cursor..source.len());
    }
    let mut end = cursor;
    for slot in signature.bytes() {
        let start = crate::trivia::skip(source, end);
        end = match (slot, source.as_bytes().get(start)) {
            (b'o' | b'O', Some(b'[')) => syntax::balanced_end(source, start, b'[', b']')?,
            (b'p', Some(b'(')) => syntax::balanced_end(source, start, b'(', b')')?,
            (b'o' | b'O' | b'p', _) => continue,
            (b'm', Some(b'{')) => syntax::balanced_end(source, start, b'{', b'}')?,
            (b'm', Some(b'\\')) => syntax::command_at(source, start)
                .map(|(name, end)| end - usize::from(name.len() > 1 && name.ends_with('*')))?,
            (b'm', Some(b'}')) => return None,
            (b'm', Some(_)) => start + source[start..].chars().next()?.len_utf8(),
            _ => return None,
        };
    }
    Some(end)
}

/// Diagnose an argument whose opening delimiter is present but never closes.
/// Absent optional arguments and missing token operands remain distinct from
/// this certain lexical failure.
pub fn unclosed_argument(
    source: &str,
    mut cursor: usize,
    signature: &str,
    kernel_item: bool,
    protected_group_end: impl Fn(usize) -> Option<usize>,
) -> Option<Range<usize>> {
    if xparse::extended(signature) {
        return None;
    }
    for slot in signature.bytes() {
        let start = crate::trivia::skip(source, cursor);
        let open = match slot {
            b'o' | b'O' => b'[',
            b'p' => b'(',
            b'd' => b'<',
            b'm' | b'g' => b'{',
            _ => return None,
        };
        if source.as_bytes().get(start) == Some(&open) {
            let close = match open {
                b'[' => b']',
                b'(' => b')',
                b'<' => b'>',
                _ => b'}',
            };
            let end = if open == b'[' && kernel_item {
                // \@item[#1] takes the first closing bracket outside a TeX group.
                xparse::until_end(source, start + 1, source.len(), "]")
            } else {
                syntax::balanced_end(source, start, open, close)
                    .or_else(|| (open == b'{').then(|| protected_group_end(start)).flatten())
            };
            let Some(end) = end else {
                return Some(start..source.len());
            };
            cursor = end;
        } else if slot == b'm' {
            cursor = if source.as_bytes().get(start) == Some(&b'\\') {
                let (name, end) = syntax::command_at(source, start)?;
                end - usize::from(name.len() > 1 && name.ends_with('*'))
            } else {
                start + source.get(start..)?.chars().next()?.len_utf8()
            };
        }
    }
    None
}
