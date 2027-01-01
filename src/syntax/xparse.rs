//! Literal xparse argument specifications and invocation boundaries.

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::ops::Range;
use std::sync::{Arc, OnceLock, RwLock};

use super::arguments::parameters::{Parameters, Pattern, Text};
use super::{balanced_end, command_at};
use crate::trivia;

#[derive(Clone, Debug)]
enum Kind {
    Mandatory,
    Optional {
        open: Cow<'static, str>,
        close: Cow<'static, str>,
        required: bool,
    },
    Token(Cow<'static, str>),
    Embellishments(Vec<String>),
    Until(Delimiter),
    Primitive(Box<Parameters>),
    Verbatim,
    Body,
    VerbatimBody,
}

#[derive(Clone, Debug)]
struct Slot {
    kind: Kind,
    skip_space: bool,
}

impl Slot {
    fn compact(&self) -> Option<char> {
        match &self.kind {
            Kind::Mandatory => Some('m'),
            Kind::Optional {
                open,
                close,
                required: false,
            } if open == "[" && close == "]" && self.skip_space => Some('o'),
            _ => None,
        }
    }
}

#[derive(Clone)]
enum Slots {
    Static(&'static [Slot]),
    Shared(Arc<[Slot]>),
}

impl fmt::Debug for Slots {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_slice().fmt(formatter)
    }
}

impl Slots {
    fn as_slice(&self) -> &[Slot] {
        match self {
            Self::Static(slots) => slots,
            Self::Shared(slots) => slots,
        }
    }
}

/// A parsed xparse argument specification in logical slot order.
#[derive(Clone, Debug)]
pub struct Signature {
    slots: Slots,
}

const SIGNATURE_CACHE_CAPACITY: usize = 256;
const SIGNATURE_CACHE_MAX_BYTES: usize = 512;

#[derive(Default)]
struct SignatureCache {
    entries: HashMap<String, Arc<[Slot]>>,
    order: VecDeque<String>,
}

impl SignatureCache {
    fn get(&self, source: &str) -> Option<&Arc<[Slot]>> {
        self.entries.get(source)
    }

    fn insert(&mut self, source: &str, slots: Arc<[Slot]>) {
        if self.entries.contains_key(source) {
            return;
        }
        let key = source.to_owned();
        self.entries.insert(key.clone(), slots);
        self.order.push_back(key);
        while self.order.len() > SIGNATURE_CACHE_CAPACITY {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            }
        }
    }
}

fn signature_cache() -> &'static RwLock<SignatureCache> {
    static CACHE: OnceLock<RwLock<SignatureCache>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(SignatureCache::default()))
}

const MANDATORY: Slot = Slot {
    kind: Kind::Mandatory,
    skip_space: true,
};
const OPTIONAL: Slot = Slot {
    kind: Kind::Optional {
        open: Cow::Borrowed("["),
        close: Cow::Borrowed("]"),
        required: false,
    },
    skip_space: true,
};
const STAR: Slot = Slot {
    kind: Kind::Token(Cow::Borrowed("*")),
    skip_space: true,
};
static MANDATORY_SLOTS: [Slot; 9] = [MANDATORY; 9];
static OPTIONAL_SLOTS: [Slot; 9] = [
    OPTIONAL, MANDATORY, MANDATORY, MANDATORY, MANDATORY, MANDATORY, MANDATORY, MANDATORY,
    MANDATORY,
];
static STAR_SLOTS: [Slot; 9] = [
    STAR, MANDATORY, MANDATORY, MANDATORY, MANDATORY, MANDATORY, MANDATORY, MANDATORY, MANDATORY,
];
static STAR_OPTIONAL_SLOTS: [Slot; 9] = [
    STAR, OPTIONAL, MANDATORY, MANDATORY, MANDATORY, MANDATORY, MANDATORY, MANDATORY, MANDATORY,
];

/// A present operand's slot index, complete spelling and body range.
#[derive(Clone, Debug)]
pub struct ArgumentSlot {
    pub range: Range<usize>,
    pub body: Range<usize>,
    pub slot: usize,
}

/// Reuse brace matches when reading calls inside a previously scanned operand.
/// Matches belong to this spelling only, including its comment and escape rules.
pub struct ArgumentReader<'a> {
    pub source: &'a str,
    groups: Vec<(usize, Option<usize>)>,
}

impl<'a> ArgumentReader<'a> {
    pub const fn new(source: &'a str) -> Self {
        Self {
            source,
            groups: Vec::new(),
        }
    }

    fn end(&mut self, start: usize) -> Option<usize> {
        let source = self.source;
        if source.as_bytes().get(start) != Some(&b'{') {
            return argument_end(source, start, source.len());
        }
        if self.groups.last().is_some_and(|&(last, _)| start <= last)
            && let Ok(i) = self.groups.binary_search_by_key(&start, |&(at, _)| at)
        {
            return self.groups[i].1;
        }
        let end = balanced_end(source, start, b'{', b'}');
        // Short groups are cheaper to rescan. Keep one large region, not an
        // index of every brace in a file full of unrelated short operands.
        if end.unwrap_or(source.len()) - start >= 512 {
            self.groups.clear();
            let mut stack = Vec::new();
            super::scan_braces(source.as_bytes(), start, true, |at, opening| {
                if opening {
                    stack.push(self.groups.len());
                    self.groups.push((at, None));
                } else if let Some(i) = stack.pop() {
                    self.groups[i].1 = Some(at + 1);
                }
            });
        }
        end
    }

    pub fn read(
        &mut self,
        signature: &Signature,
        cursor: usize,
    ) -> Option<(usize, Vec<ArgumentSlot>)> {
        let mut slots = Vec::with_capacity(signature.slots.as_slice().len());
        let end = signature.scan_with(
            self.source,
            cursor..self.source.len(),
            |at| self.end(at),
            |slot, _| {
                slots.push(slot);
                Some(())
            },
        )?;
        Some((end, slots))
    }
}

/// Tests whether a signature needs parsing beyond the compact argument alphabet.
pub fn extended(signature: &str) -> bool {
    !signature.bytes().all(|byte| b"moOpgld".contains(&byte))
}

fn token<'source>(source: &'source str, cursor: &mut usize) -> Option<&'source str> {
    *cursor = trivia::skip(source, *cursor);
    let start = *cursor;
    if let Some((name, end)) = command_at(source, start) {
        *cursor = end - usize::from(name.len() > 1 && name.ends_with('*'));
    } else {
        *cursor += source[start..].chars().next()?.len_utf8();
    }
    Some(&source[start..*cursor])
}

fn group(source: &str, cursor: &mut usize) -> Option<Range<usize>> {
    let start = trivia::skip(source, *cursor);
    *cursor = balanced_end(source, start, b'{', b'}')?;
    Some(start + 1..*cursor - 1)
}

fn embellishment_tokens(
    source: &str,
    cursor: &mut usize,
    defaults_expected: bool,
) -> Option<Vec<String>> {
    let range = group(source, cursor)?;
    let mut position = range.start;
    let mut tokens = Vec::new();
    while trivia::skip(source, position) < range.end {
        let value = token(source, &mut position)?;
        if position > range.end || tokens.iter().any(|token| token == value) {
            return None;
        }
        tokens.push(value.to_owned());
    }
    if tokens.is_empty() {
        return None;
    }
    if defaults_expected {
        let defaults = group(source, cursor)?;
        let mut position = defaults.start;
        let mut default_count = 0;
        while trivia::skip(source, position) < defaults.end {
            let begin = trivia::skip(source, position);
            if source.as_bytes()[begin] == b'{' {
                group(source, &mut position)?;
            } else {
                token(source, &mut position)?;
            }
            default_count += 1;
        }
        if default_count != tokens.len() {
            return None;
        }
    }
    Some(tokens)
}

#[expect(
    clippy::too_many_lines,
    reason = "Extended argument specifiers share one cursor and modifier state."
)]
fn parse_extended_slots(source: &str) -> Option<Vec<Slot>> {
    if let Some(text) = source
        .strip_prefix("tex{")
        .and_then(|s| s.strip_suffix('}'))
    {
        return Some(vec![Slot {
            kind: Kind::Primitive(Box::new(Parameters::from_text(text)?)),
            skip_space: true,
        }]);
    }
    let mut cursor = trivia::skip(source, 0);
    let mut slots = Vec::new();
    let mut arguments = 0;
    while cursor < source.len() {
        let mut skip_space = true;
        let mut modifiers = false;
        loop {
            match source.as_bytes().get(cursor) {
                Some(b'+' | b'!') => {
                    if source.as_bytes()[cursor] == b'!' {
                        skip_space = false;
                    }
                    cursor = trivia::skip(source, cursor + 1);
                    modifiers = true;
                }
                Some(b'>') => {
                    cursor += 1;
                    group(source, &mut cursor)?;
                    cursor = trivia::skip(source, cursor);
                    modifiers = true;
                }
                _ => break,
            }
        }
        let kind = *source.as_bytes().get(cursor)?;
        cursor += 1;
        let mut count = 1;
        let kind = match kind {
            b'm' => Kind::Mandatory,
            b'o' | b'O' => {
                if kind == b'O' {
                    group(source, &mut cursor)?;
                }
                Kind::Optional {
                    open: Cow::Borrowed("["),
                    close: Cow::Borrowed("]"),
                    required: false,
                }
            }
            b'g' | b'G' => {
                if kind == b'G' {
                    group(source, &mut cursor)?;
                }
                Kind::Optional {
                    open: Cow::Borrowed("{"),
                    close: Cow::Borrowed("}"),
                    required: false,
                }
            }
            b'd' | b'D' | b'r' | b'R' => {
                let open = token(source, &mut cursor)?;
                let close = token(source, &mut cursor)?;
                if matches!(kind, b'D' | b'R') {
                    group(source, &mut cursor)?;
                }
                Kind::Optional {
                    open: Cow::Owned(open.to_owned()),
                    close: Cow::Owned(close.to_owned()),
                    required: matches!(kind, b'r' | b'R'),
                }
            }
            b's' => Kind::Token(Cow::Borrowed("*")),
            b't' => {
                let start = trivia::skip(source, cursor);
                if source.as_bytes().get(start) == Some(&b'{') {
                    let range = group(source, &mut cursor)?;
                    let mut position = range.start;
                    let value = token(source, &mut position)?;
                    if trivia::skip(source, position) != range.end {
                        return None;
                    }
                    Kind::Token(Cow::Owned(value.to_owned()))
                } else {
                    Kind::Token(Cow::Owned(token(source, &mut cursor)?.to_owned()))
                }
            }
            b'e' | b'E' => {
                let tokens = embellishment_tokens(source, &mut cursor, kind == b'E')?;
                count = tokens.len();
                Kind::Embellishments(tokens)
            }
            b'u' => Kind::Until(Delimiter::parse(&source[group(source, &mut cursor)?])),
            b'v' => Kind::Verbatim,
            b'b' => Kind::Body,
            b'c' if trivia::skip(source, cursor) == source.len() => Kind::VerbatimBody,
            _ => return None,
        };
        if modifiers && matches!(kind, Kind::Body) && !skip_space {
            return None;
        }
        arguments += count;
        if arguments > 9 {
            return None;
        }
        slots.push(Slot { kind, skip_space });
        // In expl3 source a tilde can separate argument types. Consume it
        // only between complete slots, preserving tokens in t~, d~~ and u{~}.
        cursor = trivia::skip(source, cursor);
        if source.as_bytes().get(cursor) == Some(&b'~') {
            cursor = trivia::skip(source, cursor + 1);
            if cursor == source.len() {
                return None;
            }
        }
    }
    Some(slots)
}

impl Signature {
    pub(crate) fn has_verbatim_body(&self) -> bool {
        self.slots
            .as_slice()
            .last()
            .is_some_and(|slot| matches!(slot.kind, Kind::VerbatimBody))
    }

    /// The kernel drops the rest of the header line, then reads other-character
    /// tokens until a matching end marker. It consumes the closing line's tail.
    pub(super) fn verbatim_body_end(
        &self,
        source: &str,
        start: usize,
        name: &str,
    ) -> Option<usize> {
        let header = self.end(source, start..source.len())?;
        let mut offset = super::line_end(source, header);
        let group = format!("{{{name}}}");
        for line in source[offset..].split_inclusive('\n') {
            let mut rest = line.trim_end_matches(['\r', '\n']);
            while let Some((_, tail)) = rest.split_once(r"\end") {
                let tail = tail.trim_start_matches(' ');
                if tail.starts_with(&group) {
                    return Some(offset + line.trim_end_matches(['\r', '\n']).len());
                }
                if let Some(inner) = tail.strip_prefix('{') {
                    // A backslash in a mismatched name starts a fresh search.
                    let Some(next) = inner.find(['}', '\\']) else {
                        break;
                    };
                    let tail = &inner[next..];
                    rest = tail.strip_prefix('}').unwrap_or(tail);
                } else if let Some(first) = tail.chars().next() {
                    rest = &tail[first.len_utf8()..];
                } else {
                    break;
                }
            }
            offset += line.len();
        }
        None
    }

    /// Whitespace policy for signatures that can form source columns.
    /// Opaque readers and delimited TeX parameter text require their own layout.
    pub(crate) fn alignment_slots(&self) -> Option<Vec<bool>> {
        self.slots
            .as_slice()
            .iter()
            .map(|slot| match &slot.kind {
                Kind::Mandatory | Kind::Optional { .. } => Some(slot.skip_space),
                Kind::Token(token) if token == "*" => Some(false),
                _ => None,
            })
            .collect()
    }

    pub(crate) fn is_verbatim_slot(&self, index: usize) -> bool {
        self.slots
            .as_slice()
            .get(index)
            .is_some_and(|slot| matches!(slot.kind, Kind::Verbatim))
    }

    pub(crate) fn boolean_slots(&self) -> u16 {
        self.slots
            .as_slice()
            .iter()
            .enumerate()
            .filter(|(index, slot)| *index < 9 && matches!(slot.kind, Kind::Token(_)))
            .fold(0, |mask, (index, _)| mask | (1 << index))
    }
    /// The command lexer includes an adjacent star. A primitive reader can
    /// consume it as part of either the fixed spelling or the first operand.
    pub(crate) fn invocation_cursor(&self, source: &str, end: usize) -> usize {
        if source.as_bytes().get(end.wrapping_sub(1)) != Some(&b'*')
            || super::is_escaped(source, end - 1)
        {
            return end;
        }
        for slot in self.slots.as_slice() {
            match &slot.kind {
                Kind::Primitive(_) | Kind::Until(_) | Kind::Verbatim => return end - 1,
                Kind::Token(token) if token == "*" => return end - 1,
                Kind::Optional {
                    open,
                    required: true,
                    ..
                } if open == "*" => return end - 1,
                Kind::Optional {
                    required: false, ..
                }
                | Kind::Token(_) => (),
                _ => break,
            }
        }
        end
    }

    pub(crate) fn parse(source: &str) -> Option<Self> {
        // Built-in and compact declaration grammars share immutable slots.
        // Extended grammars keep the full parser and its validation below.
        if source.len() <= 9 {
            let (slots, tail) = match source.as_bytes() {
                [b's', b'o', ..] => (&STAR_OPTIONAL_SLOTS, &source[2..]),
                [b's', ..] => (&STAR_SLOTS, &source[1..]),
                [b'o', ..] => (&OPTIONAL_SLOTS, &source[1..]),
                _ => (&MANDATORY_SLOTS, source),
            };
            if tail.bytes().all(|byte| byte == b'm') {
                return Some(Self {
                    slots: Slots::Static(&slots[..source.len()]),
                });
            }
        }
        let cacheable = source.len() <= SIGNATURE_CACHE_MAX_BYTES;
        if cacheable
            && let Ok(cache) = signature_cache().read()
            && let Some(slots) = cache.get(source)
        {
            return Some(Self {
                slots: Slots::Shared(Arc::clone(slots)),
            });
        }
        let slots = parse_extended_slots(source)?;
        let slots = Arc::from(slots.into_boxed_slice());
        if cacheable && let Ok(mut cache) = signature_cache().write() {
            cache.insert(source, Arc::clone(&slots));
        }
        Some(Self {
            slots: Slots::Shared(slots),
        })
    }

    /// Retain compact signatures for existing m/o/O declaration consumers.
    pub(crate) fn compact(&self) -> Option<String> {
        self.slots.as_slice().iter().map(Slot::compact).collect()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.slots.as_slice().is_empty()
    }

    pub(super) fn checkpoint_slots(&self) -> Option<impl Iterator<Item = u8> + '_> {
        let slots = self.slots.as_slice();
        slots
            .iter()
            .all(|slot| slot.skip_space && slot.compact().is_some())
            .then(|| {
                slots.iter().map(|slot| {
                    if matches!(slot.kind, Kind::Mandatory) {
                        b'm'
                    } else {
                        b'o'
                    }
                })
            })
    }

    pub(crate) fn ranges(&self, source: &str, body: Range<usize>) -> Option<Vec<Range<usize>>> {
        let mut ranges = Vec::with_capacity(self.slots.as_slice().len());
        self.scan(source, body, |argument, _| ranges.push(argument.range))?;
        Some(ranges)
    }

    pub(crate) fn slot_ranges(
        &self,
        source: &str,
        body: Range<usize>,
    ) -> Option<Vec<ArgumentSlot>> {
        let mut ranges = Vec::with_capacity(self.slots.as_slice().len());
        self.scan(source, body, |argument, _| ranges.push(argument))?;
        Some(ranges)
    }

    pub(crate) fn literal_ranges(&self, source: &str, body: Range<usize>) -> Vec<Range<usize>> {
        if let [
            Slot {
                kind: Kind::Primitive(parameters),
                ..
            },
        ] = self.slots.as_slice()
            && parameters.count() == 0
        {
            let start = trivia::skip_until(source, body.start, body.end);
            return self
                .end(source, body)
                .filter(|&end| end > start)
                .map(|end| std::iter::once(start..end).collect())
                .unwrap_or_default();
        }
        if let [slot] = self.slots.as_slice()
            && matches!(slot.kind, Kind::Mandatory)
        {
            let start = if slot.skip_space {
                trivia::skip_until(source, body.start, body.end)
            } else {
                body.start
            };
            if source.as_bytes().get(start) == Some(&b'{') {
                // A macro receives the token without the argument braces. A
                // primitive such as \\show cannot take the closing brace as
                // its operand while the formatter scans that argument.
                let token = trivia::skip_until(source, start + 1, body.end);
                if let Some(("show" | "string" | "meaning" | "noexpand", end)) =
                    command_at(source, token)
                    && end <= body.end
                    && source
                        .as_bytes()
                        .get(trivia::skip_until(source, end, body.end))
                        == Some(&b'}')
                {
                    return std::iter::once(token..end).collect();
                }
                return Vec::new();
            }
            if source.as_bytes().get(start) != Some(&b'\\') {
                return Vec::new();
            }
        }
        let mut ranges = Vec::new();
        let end = self.scan(source, body, |argument, literal| {
            if literal && !argument.range.is_empty() {
                ranges.push(argument.range);
            }
        });
        if end.is_none() {
            ranges.clear();
        }
        ranges
    }

    pub(crate) fn masked_ranges(
        &self,
        source: &str,
        start: usize,
        mask: u16,
    ) -> Option<Vec<Range<usize>>> {
        let mut ranges = Vec::new();
        let mut previous = start;
        self.try_scan(source, start..source.len(), |argument, _| {
            let range = argument.range;
            let gap = &source[previous..range.start];
            let operand = &source[range.clone()];
            if gap
                .split_inclusive('\n')
                .skip(1)
                .any(|line| line.ends_with('\n') && line.trim().is_empty())
                || gap.contains("^^")
                || source[range.start..].starts_with("^^")
                || range == argument.body
                    && operand.strip_prefix('\\').is_some_and(|name| {
                        name.chars().count() > 1
                            && !name.bytes().all(|byte| byte.is_ascii_alphabetic())
                    })
                || source.as_bytes().get(range.start) == Some(&b'[')
                    && argument.body.start == range.start + 1
                    && source[argument.body.clone()].contains(']')
                    && until_end(source, argument.body.start, range.end, "]") != Some(range.end)
            {
                return None;
            }
            previous = range.end;
            if mask & (1 << argument.slot) != 0 && !range.is_empty() {
                ranges.push(range);
            }
            Some(())
        })?;
        Some(ranges)
    }

    pub(crate) fn end(&self, source: &str, body: Range<usize>) -> Option<usize> {
        self.scan(source, body, |_, _| {})
    }

    pub(crate) fn scan(
        &self,
        source: &str,
        body: Range<usize>,
        mut visit: impl FnMut(ArgumentSlot, bool),
    ) -> Option<usize> {
        self.try_scan(source, body, |slot, literal| {
            visit(slot, literal);
            Some(())
        })
    }

    /// Visits are provisional until the complete signature succeeds. Returning
    /// `None` from the visitor also stops the scan.
    pub(crate) fn try_scan(
        &self,
        source: &str,
        body: Range<usize>,
        visit: impl FnMut(ArgumentSlot, bool) -> Option<()>,
    ) -> Option<usize> {
        let limit = body.end;
        self.scan_with(
            source,
            body,
            |start| argument_end(source, start, limit),
            visit,
        )
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Slot readers advance a common argument cursor in signature order."
    )]
    fn scan_with(
        &self,
        source: &str,
        body: Range<usize>,
        mut mandatory_end: impl FnMut(usize) -> Option<usize>,
        mut visit: impl FnMut(ArgumentSlot, bool) -> Option<()>,
    ) -> Option<usize> {
        let mut cursor = body.start;
        let mut argument_slot = 0;
        for slot in self.slots.as_slice() {
            let start = if slot.skip_space {
                trivia::skip_until(source, cursor, body.end)
            } else {
                cursor
            };
            match &slot.kind {
                Kind::Mandatory => {
                    let end = mandatory_end(start)?;
                    let body = argument_body(source, start..end);
                    visit(
                        ArgumentSlot {
                            range: start..end,
                            body,
                            slot: argument_slot,
                        },
                        source.as_bytes()[start] == b'\\',
                    )?;
                    cursor = end;
                }
                Kind::Optional {
                    open,
                    close,
                    required,
                } => {
                    if matches_token(source, start, body.end, open) {
                        let end = delimited_end(source, start, body.end, open, close)?;
                        visit(
                            ArgumentSlot {
                                range: start..end,
                                body: start + open.len()..end - close.len(),
                                slot: argument_slot,
                            },
                            open != "[" && open != "{",
                        )?;
                        cursor = end;
                    } else if *required {
                        return None;
                    }
                }
                Kind::Token(token) => {
                    if matches_token(source, start, body.end, token) {
                        cursor = start + token.len();
                        visit(
                            ArgumentSlot {
                                range: start..cursor,
                                body: start..cursor,
                                slot: argument_slot,
                            },
                            token.starts_with('\\'),
                        )?;
                    }
                }
                Kind::Embellishments(tokens) => {
                    scan_embellishments(
                        source,
                        body.end,
                        &mut cursor,
                        slot.skip_space,
                        tokens,
                        argument_slot,
                        &mut visit,
                    )?;
                }
                Kind::Until(delimiter) => {
                    let skip = slot.skip_space
                        && (cursor == body.start || follows_space_or_word(source, cursor));
                    let (operand, end) =
                        delimiter.read(source, if skip { start } else { cursor }..body.end)?;
                    visit(
                        ArgumentSlot {
                            range: operand.start..end,
                            body: operand,
                            slot: argument_slot,
                        },
                        true,
                    )?;
                    cursor = end;
                }
                Kind::Verbatim => {
                    let end = verbatim_end(source, start, body.end)?;
                    let width = source[start..].chars().next()?.len_utf8();
                    visit(
                        ArgumentSlot {
                            range: start..end,
                            body: start + width..end - width,
                            slot: argument_slot,
                        },
                        true,
                    )?;
                    cursor = end;
                }
                Kind::Body | Kind::VerbatimBody => (),
                Kind::Primitive(params) => {
                    let mut input = Text::new(source, body, true)?;
                    return params.read(&mut input, cursor, |slot, range, operand, delimited| {
                        let literal = delimited
                            || range.start != operand.start
                            || source.as_bytes().get(operand.start) == Some(&b'\\');
                        let body = if delimited {
                            operand
                        } else {
                            argument_body(source, operand)
                        };
                        visit(ArgumentSlot { range, body, slot }, literal)
                    });
                }
            }
            argument_slot += match &slot.kind {
                Kind::Embellishments(tokens) => tokens.len(),
                _ => 1,
            };
        }
        Some(cursor)
    }
}

fn scan_embellishments(
    source: &str,
    limit: usize,
    cursor: &mut usize,
    skip_space: bool,
    tokens: &[String],
    argument_slot: usize,
    visit: &mut impl FnMut(ArgumentSlot, bool) -> Option<()>,
) -> Option<()> {
    let mut seen = [false; 9];
    let mut next = *cursor;
    loop {
        let token_start = if skip_space {
            trivia::skip_until(source, next, limit)
        } else {
            next
        };
        let Some(index) = tokens
            .iter()
            .enumerate()
            .position(|(i, token)| !seen[i] && matches_token(source, token_start, limit, token))
        else {
            break;
        };
        let token_end = token_start + tokens[index].len();
        let argument = trivia::skip_until(source, token_end, limit);
        let end = argument_end(source, argument, limit)?;
        visit(
            ArgumentSlot {
                range: token_start..end,
                body: argument_body(source, argument..end),
                slot: argument_slot + index,
            },
            true,
        )?;
        seen[index] = true;
        next = end;
        *cursor = end;
    }
    Some(())
}

fn argument_body(source: &str, range: Range<usize>) -> Range<usize> {
    if source.as_bytes().get(range.start) == Some(&b'{') {
        range.start + 1..range.end - 1
    } else {
        range
    }
}

fn matches_token(source: &str, start: usize, limit: usize, value: &str) -> bool {
    source
        .get(start..limit)
        .is_some_and(|text| text.starts_with(value))
        && (!value.starts_with('\\')
            || command_at(source, start).is_some_and(|(name, end)| {
                end - usize::from(name.len() > 1 && name.ends_with('*')) == start + value.len()
            }))
}

fn argument_end(source: &str, start: usize, limit: usize) -> Option<usize> {
    if start >= limit || source.as_bytes()[start] == b'}' {
        return None;
    }
    let end = if source.as_bytes()[start] == b'{' {
        balanced_end(source, start, b'{', b'}')?
    } else if let Some((name, end)) = command_at(source, start) {
        end - usize::from(name.len() > 1 && name.ends_with('*'))
    } else {
        start + source[start..].chars().next()?.len_utf8()
    };
    (end <= limit).then_some(end)
}

fn delimited_end(
    source: &str,
    start: usize,
    limit: usize,
    open: &str,
    close: &str,
) -> Option<usize> {
    let mut cursor = start + open.len();
    if super::no_closing_bracket(source, cursor, close) {
        return None;
    }
    let mut depth = 1;
    while cursor < limit {
        if source.as_bytes()[cursor] == b'%' {
            cursor = trivia::skip_until(source, cursor, limit);
            continue;
        }
        if matches_token(source, cursor, limit, close) {
            depth -= 1;
            cursor += close.len();
            if depth == 0 {
                return Some(cursor);
            }
        } else if open != close && matches_token(source, cursor, limit, open) {
            depth += 1;
            cursor += open.len();
        } else if source.as_bytes()[cursor] == b'}' {
            // An unmatched outer group cannot belong to this argument. In
            // particular, expansion-dependent delimiters must not search past
            // their enclosing declaration into unrelated source.
            return None;
        } else {
            cursor = argument_end(source, cursor, limit)?;
        }
    }
    None
}

fn follows_space_or_word(source: &str, cursor: usize) -> bool {
    let prefix = &source[..cursor];
    if prefix.ends_with([' ', '\t', '\r', '\n']) {
        return true;
    }
    let word =
        prefix.trim_end_matches(|ch: char| ch.is_alphabetic() || matches!(ch, '@' | '_' | ':'));
    word.len() < prefix.len() && word.ends_with('\\') && !super::is_escaped(word, word.len() - 1)
}

#[derive(Clone, Debug)]
enum Delimiter {
    Literal(String),
    Tokens(Pattern),
}

impl Delimiter {
    fn parse(text: &str) -> Self {
        // Keep single characters and long plain spellings on the literal
        // search path. Compile the other token sequences once per signature.
        if !fast_literal(text)
            && let Some(pattern) = Pattern::delimiter(text)
        {
            return Self::Tokens(pattern);
        }
        // Document specifications can also contain literal groups or hash
        // markers that cannot occur in primitive parameter text.
        Self::Literal(text.to_owned())
    }

    fn read(&self, source: &str, range: Range<usize>) -> Option<(Range<usize>, usize)> {
        match self {
            Self::Tokens(pattern) => pattern.find(&mut Text::new(source, range, false)?),
            Self::Literal(text) => {
                let end = literal_end(source, range.start, range.end, text);
                // Comments can split a long delimiter into non-contiguous fragments.
                if text.len() >= 16
                    && fast_literal(text)
                    && source[range.start..end.unwrap_or(range.end)].contains('%')
                {
                    return Pattern::delimiter(text)?.find(&mut Text::new(source, range, false)?);
                }
                let end = end?;
                Some((range.start..end - text.len(), end))
            }
        }
    }
}

fn fast_literal(text: &str) -> bool {
    (text.len() == 1 || text.len() >= 16)
        && !text.contains(['\\', '%', '{', '}', ' ', '\t', '\r', '\n'])
}

pub(super) fn until_end(
    source: &str,
    start: usize,
    limit: usize,
    delimiter: &str,
) -> Option<usize> {
    if fast_literal(delimiter) && delimiter.len() == 1
        || delimiter.starts_with('\\') && delimiter.len() == 2
    {
        return literal_end(source, start, limit, delimiter);
    }
    Delimiter::parse(delimiter)
        .read(source, start..limit)
        .map(|(_, end)| end)
}

fn literal_end(source: &str, start: usize, limit: usize, delimiter: &str) -> Option<usize> {
    if delimiter.is_empty() {
        return Some(start);
    }
    if delimiter == "]" && super::no_closing_bracket(source, start, delimiter) {
        return None;
    }
    let mut cursor = start;
    if delimiter.len() >= 16 && !delimiter.contains('\\') {
        // Keep the next literal match until a group, comment or command
        // consumes its start. Resume there to allow overlapping matches.
        loop {
            let candidate = cursor + source.get(cursor..limit)?.find(delimiter)?;
            while let Some(offset) = source[cursor..candidate].find(['{', '}', '%', '\\']) {
                cursor += offset;
                cursor = if source.as_bytes()[cursor] == b'%' {
                    trivia::skip_until(source, cursor, limit)
                } else {
                    argument_end(source, cursor, limit)?
                };
                if cursor > candidate {
                    break;
                }
            }
            if cursor <= candidate {
                return Some(candidate + delimiter.len());
            }
        }
    }
    let command_delimiter = delimiter.starts_with('\\');
    while cursor < limit {
        if command_delimiter {
            // A command delimiter can only start at an escape. Stop at any
            // other token that changes how the following text is scanned.
            cursor += source.as_bytes()[cursor..limit]
                .iter()
                .position(|byte| matches!(byte, b'\\' | b'{' | b'}' | b'%'))?;
        }
        if source[cursor..limit].starts_with(delimiter)
            && delimiter.rfind('\\').is_none_or(|last| {
                command_at(delimiter, last).is_none_or(|(_, end)| end < delimiter.len())
                    || matches_token(source, cursor + last, limit, &delimiter[last..])
            })
        {
            return Some(cursor + delimiter.len());
        }
        if source.as_bytes()[cursor] == b'}' {
            return None;
        }
        if source.as_bytes()[cursor] == b'%' {
            cursor = trivia::skip_until(source, cursor, limit);
        } else {
            cursor = argument_end(source, cursor, limit)?;
        }
    }
    None
}

fn verbatim_end(source: &str, start: usize, limit: usize) -> Option<usize> {
    let delimiter = source[start..limit].chars().next()?;
    if delimiter.is_ascii_whitespace() || delimiter == '\\' {
        return None;
    }
    let begin = start + delimiter.len_utf8();
    let end = if delimiter == '{' {
        crate::packages::code::raw_group_end(&source[..limit], start)?
    } else {
        begin + source[begin..limit].find(delimiter)? + delimiter.len_utf8()
    };
    (!source[begin..end].contains(['\r', '\n'])).then_some(end)
}
