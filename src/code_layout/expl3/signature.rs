//! Compile parameter texts into ordered token sequences. Delimiters belong to
//! the call spelling, never to the corresponding replacement parameter.
use super::{
    Argument, ArgumentKind, Call, Range, Strategy,
    cst::{Cst, Kind},
    document_header, expl3_semantics, is_expl3_name, read_builtin, syntax, trivia,
};
use crate::syntax::arguments::parameters::{Atom, Parameters, Stream, Token};
use std::{borrow::Cow, collections::HashMap};

struct Leaves<'a> {
    source: &'a str,
    cst: &'a Cst,
    index: usize,
    limit: usize,
}

impl<'a> Leaves<'a> {
    fn new(source: &'a str, cst: &'a Cst, range: Range<usize>) -> Self {
        Self {
            source,
            cst,
            index: cst.index(range.start),
            limit: range.end,
        }
    }
}

impl<'a> Iterator for Leaves<'a> {
    type Item = Token<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        self.index = self.cst.skip(self.index);
        let leaf = self.cst.tokens.get(self.index)?;
        if leaf.range.start >= self.limit {
            return None;
        }
        self.index += 1;
        let atom = if leaf.range.end > self.limit {
            Atom::Invalid
        } else {
            let text = &self.source[leaf.range.clone()];
            match leaf.kind {
                Kind::Word | Kind::Symbol
                    if matches!(
                        leaf.control(self.source),
                        Some("ExplSyntaxOn" | "ExplSyntaxOff")
                    ) =>
                {
                    Atom::Invalid
                }
                Kind::Word | Kind::Symbol => Atom::Control(Cow::Borrowed(text)),
                Kind::Character(code) => Atom::Character(text.chars().next()?, code),
                Kind::Space => Atom::Space,
                Kind::Parameter => Atom::Parameter,
                Kind::Open => Atom::Open,
                Kind::Verbatim => Atom::Opaque,
                Kind::Newline => Atom::Control(Cow::Borrowed(r"\par")),
                _ => Atom::Invalid,
            }
        };
        Some(Token {
            atom,
            range: leaf.range.clone(),
        })
    }
}

impl<'a> Stream<'a> for Leaves<'a> {
    fn operand_end(&mut self, first: &Token<'a>) -> Option<usize> {
        let end = self
            .cst
            .argument_end(self.source.get(..self.limit)?, first.range.start)?;
        self.index = self.cst.index(end);
        Some(end)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Reader {
    Parameters(Parameters),
    Document(String),
    Section,
    Builtin(String),
    Unknown,
}

impl Reader {
    pub fn named(name: &str) -> Self {
        match name {
            "chapter" | "section" | "subsection" | "subsubsection" | "paragraph"
            | "subparagraph" | "part" => Self::Document("som".into()),
            "LT@array" => Self::Document("r[]m".into()),
            "footnotesize" | "normalsize" | "small" | "large" | "scriptsize" => {
                Self::Document(String::new())
            }
            "item" => Self::Document("o".into()),
            _ if is_expl3_name(name) => Self::Builtin(name.to_owned()),
            _ => Self::Unknown,
        }
    }

    pub fn parameters(source: &str, cst: &Cst, range: Range<usize>) -> Self {
        Parameters::compile(Leaves::new(source, cst, range)).map_or(Self::Unknown, Self::Parameters)
    }

    pub fn branches(&self, suffix: &str) -> Self {
        match self {
            Self::Parameters(params) => Self::Parameters(params.with_branches(suffix.len())),
            Self::Builtin(name) => Self::Builtin(format!("{name}{suffix}")),
            _ => Self::Unknown,
        }
    }

    // A parameter substitution can supply intermediate separators. Only a
    // literal final separator outside groups establishes a recovery point.
    pub fn dynamic_end(
        &self,
        source: &str,
        cst: &Cst,
        start: usize,
        limit: usize,
    ) -> Option<usize> {
        let Self::Parameters(params) = self else {
            return None;
        };
        let delimiter = params.final_delimiter()?;
        let mut input = Leaves::new(source, cst, start..limit);
        loop {
            let token = input.next()?;
            match token.atom {
                Atom::Invalid | Atom::Opaque => return None,
                Atom::Parameter => return delimiter.find(&mut input).map(|(_, end)| end),
                Atom::Open => {
                    input.operand_end(&token)?;
                }
                _ => {}
            }
        }
    }

    pub fn read<'a>(
        &self,
        source: &str,
        cst: &Cst,
        name: &'a str,
        start: usize,
        limit: usize,
    ) -> Option<Call<'a>> {
        let text = source.get(..limit)?;
        let (base, signature) = expl3_semantics::split_name(name).unwrap_or((name, ""));
        let mut arguments = Vec::new();
        let end = match self {
            Self::Unknown => return None,
            Self::Section => {
                // The starred sectioning path bypasses the optional short title.
                let spec = if text[trivia::skip(text, start)..].starts_with('*') {
                    "sm"
                } else {
                    "om"
                };
                return Self::Document(spec.into()).read(source, cst, name, start, limit);
            }
            Self::Builtin(original) => {
                let call = read_builtin(text, original, start, Some(cst))?;
                arguments = call.arguments;
                call.end
            }
            Self::Document(spec) => {
                syntax::xparse::Signature::parse(spec)?.scan(text, start..limit, |slot, _| {
                    arguments.push(Argument {
                        kind: ArgumentKind::Delimited,
                        strategy: Strategy::Document(slot.slot),
                        range: slot.range,
                    });
                })?
            }
            Self::Parameters(params) => {
                let aligned = signature.len() == params.count();
                let mut input = Leaves::new(source, cst, start..limit);
                params.read(&mut input, start, |index, _, range, delimited| {
                    let spec = signature.as_bytes().get(index).copied().filter(|_| aligned);
                    let kind = if delimited {
                        ArgumentKind::Delimited
                    } else {
                        match spec {
                            Some(b'N') => ArgumentKind::Token,
                            Some(b'V') => ArgumentKind::Value,
                            Some(b'T' | b'F') => ArgumentKind::Branch,
                            _ => ArgumentKind::General,
                        }
                    };
                    arguments.push(Argument {
                        range,
                        kind,
                        strategy: spec.map_or(Strategy::Literal, Strategy::from_spec),
                    });
                    Some(())
                })?
            }
        };
        Some(Call {
            name,
            base,
            signature,
            arguments,
            fixed_spelling: matches!(self, Self::Parameters(p) if p.fixed_prefix()),
            end,
        })
    }
}

// Only unambiguous forward declarations are eligible for delayed code.
#[derive(Default)]
pub struct Shapes(HashMap<String, (usize, Reader)>);

impl Shapes {
    pub(super) fn from_tokens(source: &str, cst: &Cst) -> Self {
        let mut shapes = Self::default();
        let mut skip = 0;
        let mut depth = 0usize;
        for (index, token) in cst.tokens.iter().enumerate() {
            if token.range.start < skip {
                continue;
            }
            if let Some(after) = cst.after_group(index) {
                skip = cst.tokens[after - 1].range.end;
                continue;
            }
            let Some(name) = token.control(source) else {
                continue;
            };
            match name {
                "begingroup" | "group_begin:" => depth += 1,
                "endgroup" | "group_end:" => depth = depth.saturating_sub(1),
                _ => {}
            }
            if depth != 0 || !token.expl3 {
                continue;
            }
            let end = token.range.end;
            let (target, reader) = if let Some((target, value, finish, _)) =
                syntax::command_copy(source, name, end)
            {
                skip = finish;
                (
                    target,
                    shapes
                        .0
                        .get(value)
                        .map_or_else(|| Reader::named(value), |(_, reader)| reader.clone()),
                )
            } else if expl3_semantics::definition_variant(name).is_some_and(|v| v.starts_with("Np"))
                && let Some((target, finish)) =
                    syntax::command_at(source, trivia::skip(source, end))
                && let Some(body) = syntax::parameter_text_end(source, finish)
            {
                skip = syntax::delayed_data_end(source, name, end).unwrap_or(body);
                (target, Reader::parameters(source, cst, finish..body))
            } else if let Some((target, spec, finish)) = document_header(source, name, end) {
                skip = syntax::delayed_data_end(source, name, end).unwrap_or(finish);
                (target, Reader::Document(spec.replace('~', " ")))
            } else {
                continue;
            };
            shapes
                .0
                .entry(target.to_owned())
                .and_modify(|(_, previous)| {
                    if *previous != reader {
                        *previous = Reader::Unknown;
                    }
                })
                .or_insert((token.range.start, reader));
        }
        shapes
    }

    pub(super) fn get(&self, name: &str) -> Option<&(usize, Reader)> {
        self.0.get(name)
    }
}
