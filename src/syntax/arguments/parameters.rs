//! Primitive TeX parameter texts. Both token sources retain byte offsets so a
//! matched delimiter can span ignored characters without changing its spelling.

use crate::syntax;
use std::{borrow::Cow, collections::VecDeque, ops::Range};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Atom<'a> {
    Control(Cow<'a, str>),
    Character(char, u8),
    Space,
    Parameter,
    Open,
    Opaque,
    Invalid,
}

impl Atom<'_> {
    fn literal(self) -> Option<Atom<'static>> {
        Some(match self {
            Self::Control(name) => Atom::Control(Cow::Owned(name.into_owned())),
            Self::Character(ch, code) => Atom::Character(ch, code),
            Self::Space => Atom::Space,
            _ => return None,
        })
    }
}

pub struct Token<'a> {
    pub atom: Atom<'a>,
    pub range: Range<usize>,
}

pub trait Stream<'a>: Iterator<Item = Token<'a>> {
    fn next_delimiter(&mut self, _expected: &Atom<'_>) -> Option<Token<'a>> {
        self.next()
    }

    /// Advance over the remainder of a group or a single undelimited operand.
    fn operand_end(&mut self, first: &Token<'a>) -> Option<usize>;
}

pub struct Text<'a> {
    source: &'a str,
    cursor: usize,
    limit: usize,
    skip_space: bool,
    new_line: bool,
}

impl<'a> Text<'a> {
    pub fn new(source: &'a str, range: Range<usize>, skip_space: bool) -> Option<Self> {
        source.get(range.clone())?;
        Some(Self {
            source,
            cursor: range.start,
            limit: range.end,
            skip_space,
            new_line: false,
        })
    }
}

impl<'a> Iterator for Text<'a> {
    type Item = Token<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let text = &self.source[..self.limit];
        while self.cursor < self.limit {
            let start = self.cursor;
            let ch = text[start..].chars().next()?;
            self.cursor += ch.len_utf8();
            let atom = match ch {
                '%' => {
                    self.cursor = text[start..]
                        .find(['\n', '\r'])
                        .map_or(self.limit, |i| start + i);
                    self.skip_space = true;
                    self.new_line = false;
                    continue;
                }
                ' ' | '\t' | '\n' | '\r' => {
                    if ch == '\r' && self.source[self.cursor..].starts_with('\n') {
                        if self.cursor == self.limit {
                            return None;
                        }
                        self.cursor += 1;
                    }
                    let paragraph = self.new_line && matches!(ch, '\r' | '\n');
                    self.new_line |= matches!(ch, '\r' | '\n');
                    if paragraph {
                        Atom::Control(Cow::Borrowed(r"\par"))
                    } else if self.skip_space {
                        continue;
                    } else {
                        Atom::Space
                    }
                }
                '\\' => {
                    // Read the full control word even at a bounded scan's right
                    // edge. A truncated prefix must never match a delimiter.
                    let Some((name, end)) = syntax::command_at(self.source, start) else {
                        return Some(Token {
                            atom: Atom::Invalid,
                            range: start..self.cursor,
                        });
                    };
                    let star = usize::from(name.len() > 1 && name.ends_with('*'));
                    self.cursor = end - star;
                    if self.cursor > self.limit {
                        return Some(Token {
                            atom: Atom::Invalid,
                            range: start..self.limit,
                        });
                    }
                    Atom::Control(Cow::Borrowed(&text[start..self.cursor]))
                }
                '#' => Atom::Parameter,
                '{' => Atom::Open,
                '}' | '\u{7f}' => Atom::Invalid,
                '\0' => continue,
                _ => Atom::Character(ch, syntax::default_catcode(ch as u32)),
            };
            self.new_line = matches!(ch, '\r' | '\n');
            self.skip_space = matches!(atom, Atom::Space)
                || matches!(&atom, Atom::Control(name) if name[1..].starts_with(|c: char| c.is_alphabetic() || matches!(c, '@' | '_' | ':' | ' ' | '\t')));
            return Some(Token {
                atom,
                range: start..self.cursor,
            });
        }
        None
    }
}

impl<'a> Stream<'a> for Text<'a> {
    fn next_delimiter(&mut self, expected: &Atom<'_>) -> Option<Token<'a>> {
        let mut token = self.next()?;
        if let (Atom::Control(word), Atom::Control(actual)) = (expected, &token.atom)
            && actual
                .strip_prefix(word.as_ref())
                .is_some_and(|rest| rest.starts_with(':'))
            && word[1..].chars().all(char::is_alphabetic)
        {
            let prefix = &self.source[..token.range.start];
            let catcode = &crate::source::character_reader::CATCODE;
            if !prefix.contains(r"\ExplSyntaxOn")
                && !prefix.contains(r"\ProvidesExpl")
                && !catcode.find_iter(prefix.as_bytes()).any(|at| {
                    syntax::literal_catcode_assignment(prefix, at + catcode.needle().len(), false)
                        .is_some_and(|(value, code, _)| value == u32::from(b':') && code != 12)
                })
            {
                self.cursor = token.range.start + word.len();
                token.range.end = self.cursor;
                token.atom = Atom::Control(Cow::Borrowed(&self.source[token.range.clone()]));
            }
        }
        Some(token)
    }

    fn operand_end(&mut self, first: &Token<'a>) -> Option<usize> {
        match first.atom {
            Atom::Open => {
                self.cursor = syntax::balanced_end(
                    &self.source[..self.limit],
                    first.range.start,
                    b'{',
                    b'}',
                )?;
                self.skip_space = false;
            }
            Atom::Invalid | Atom::Opaque => return None,
            _ => {}
        }
        Some(self.cursor)
    }
}

/// Failure links retain overlapping candidates without rescanning the input.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pattern {
    atoms: Vec<Atom<'static>>,
    fallback: Vec<usize>,
}

impl Pattern {
    fn push(&mut self, atom: Atom<'static>) {
        let mut matched = self.fallback.last().copied().unwrap_or_default();
        while matched > 0 && self.atoms[matched] != atom {
            matched = self.fallback[matched - 1];
        }
        if self.atoms.get(matched) == Some(&atom) {
            matched += 1;
        }
        self.fallback.push(matched);
        self.atoms.push(atom);
    }

    pub fn delimiter(text: &str) -> Option<Self> {
        let mut pattern = Self::default();
        for token in Text::new(text, 0..text.len(), false)? {
            pattern.push(token.atom.literal()?);
        }
        (!pattern.atoms.is_empty()).then_some(pattern)
    }

    fn spelling(&self) -> Option<String> {
        let mut text = String::new();
        for atom in &self.atoms {
            match atom {
                Atom::Control(name) => text.push_str(name),
                Atom::Character(ch, _) => text.push(*ch),
                Atom::Space => text.push(' '),
                _ => return None,
            }
        }
        // Adjacent letters following a control word would merge on re-lexing.
        (Self::delimiter(&text).as_ref() == Some(self)).then_some(text)
    }

    fn prefix<'a>(&self, input: &mut impl Stream<'a>) -> Option<Range<usize>> {
        let mut first = None;
        let mut end = 0;
        for atom in &self.atoms {
            let token = input.next_delimiter(atom)?;
            if token.atom != *atom {
                return None;
            }
            first.get_or_insert(token.range.start);
            end = delimiter_end(&token);
        }
        Some(first?..end)
    }

    /// Return the operand and the end of its delimiter. Record candidate
    /// offsets because token widths and intervening comments vary by call.
    pub fn find<'a>(&self, input: &mut impl Stream<'a>) -> Option<(Range<usize>, usize)> {
        let mut starts = VecDeque::new();
        let mut first = None;
        let mut previous = None;
        loop {
            let token = input.next_delimiter(&self.atoms[starts.len()])?;
            let at = *first.get_or_insert(token.range.start);
            if matches!(token.atom, Atom::Invalid | Atom::Opaque) {
                return None;
            }
            while !starts.is_empty() && self.atoms[starts.len()] != token.atom {
                let retain = self.fallback[starts.len() - 1];
                starts.drain(..starts.len() - retain);
            }
            if self.atoms[starts.len()] == token.atom {
                let stop = previous.unwrap_or(at);
                if starts.len() + 1 == self.atoms.len() {
                    return Some((
                        at..starts.front().copied().unwrap_or(stop),
                        delimiter_end(&token),
                    ));
                }
                starts.push_back(stop);
            }
            previous = Some(if token.atom == Atom::Open {
                input.operand_end(&token)?
            } else {
                token.range.end
            });
        }
    }
}

// TeX puts the opening brace of a terminal hash-brace delimiter back into
// the input. Leave it visible to the enclosing structural parser.
fn delimiter_end(token: &Token<'_>) -> usize {
    if token.atom == Atom::Open {
        token.range.start
    } else {
        token.range.end
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Parameters {
    prefix: Pattern,
    fields: Vec<Pattern>,
}

impl Parameters {
    pub fn compile<'a>(tokens: impl Iterator<Item = Token<'a>>) -> Option<Self> {
        let mut tokens = tokens.peekable();
        let mut params = Self::default();
        let mut level = None;
        while let Some(token) = tokens.next() {
            let field = params.fields.last_mut().unwrap_or(&mut params.prefix);
            if token.atom != Atom::Parameter {
                field.push(token.atom.literal()?);
                continue;
            }
            let mut count = 1usize;
            while tokens.next_if(|t| t.atom == Atom::Parameter).is_some() {
                count += 1;
            }
            if !count.is_power_of_two() || *level.get_or_insert(count) != count {
                return None;
            }
            let Some(number) = tokens.next() else {
                field.push(Atom::Open);
                break;
            };
            if params.fields.len() == 9
                || number.atom
                    != Atom::Character(
                        char::from(b'1' + u8::try_from(params.fields.len()).ok()?),
                        12,
                    )
            {
                return None;
            }
            params.fields.push(Pattern::default());
        }
        Some(params)
    }

    pub fn from_text(text: &str) -> Option<Self> {
        Self::compile(Text::new(text, 0..text.len(), true)?)
    }

    pub fn signature(&self) -> Option<String> {
        if !self.fixed_prefix() && self.fields.iter().all(|p| p.atoms.is_empty()) {
            return Some("m".repeat(self.count()));
        }
        let mut slots = Vec::new();
        let mut fields = self.fields.iter();
        if self.fixed_prefix() {
            let first = fields.next()?;
            // xparse r normally nests its opening delimiter, while primitive
            // TeX only nests brace groups. Keep the conventional math reader.
            if self.prefix.atoms.len() != 1
                || first.atoms.len() != 1
                || (self.prefix != *first && self.prefix.spelling()? != "$")
                || first.atoms[0] == Atom::Space
            {
                return None;
            }
            slots.push(format!(
                "r{} {}",
                self.prefix.spelling()?,
                first.spelling()?
            ));
        }
        for field in fields {
            slots.push(if field.atoms.is_empty() {
                "m".to_owned()
            } else {
                format!("u{{{}}}", field.spelling()?)
            });
        }
        Some(slots.join(" "))
    }

    pub const fn count(&self) -> usize {
        self.fields.len()
    }

    pub const fn fixed_prefix(&self) -> bool {
        !self.prefix.atoms.is_empty()
    }

    pub fn with_branches(&self, count: usize) -> Self {
        let mut params = self.clone();
        params
            .fields
            .resize_with(self.count() + count, Pattern::default);
        params
    }

    pub fn final_delimiter(&self) -> Option<&Pattern> {
        self.fields.last().filter(|p| !p.atoms.is_empty())
    }

    pub fn read<'a>(
        &self,
        input: &mut impl Stream<'a>,
        start: usize,
        mut visit: impl FnMut(usize, Range<usize>, Range<usize>, bool) -> Option<()>,
    ) -> Option<usize> {
        let mut cursor = start;
        let mut prefix = None;
        if self.fixed_prefix() {
            let range = self.prefix.prefix(input)?;
            prefix = Some(range.start);
            cursor = range.end;
        }
        for (index, pattern) in self.fields.iter().enumerate() {
            let delimited = !pattern.atoms.is_empty();
            let (operand, end) = if delimited {
                pattern.find(input)?
            } else {
                let first = input.find(|t| t.atom != Atom::Space)?;
                let end = input.operand_end(&first)?;
                (first.range.start..end, end)
            };
            cursor = end;
            let range = prefix.take().unwrap_or(operand.start)..end;
            visit(index, range, operand, delimited)?;
        }
        Some(cursor)
    }
}
