//! Compile parameter texts into ordered token sequences. Delimiters belong to
//! the call spelling, never to the corresponding replacement parameter.
use super::{
    Argument, ArgumentKind, Call,
    cst::{Cst, Kind},
    *,
};
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Literal(Kind, String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Parameters {
    prefix: Vec<Literal>,
    fields: Vec<Vec<Literal>>,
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
        let mut params = Parameters {
            prefix: Vec::new(),
            fields: Vec::new(),
        };
        let mut i = cst.index(range.start);
        let mut level = None;
        while let Some(t) = cst.tokens.get(i).filter(|t| t.range.start < range.end) {
            i += 1;
            if t.trivia() {
                continue;
            }
            if t.kind == Kind::Parameter {
                let first = i - 1;
                while cst.tokens.get(i).is_some_and(|t| t.kind == Kind::Parameter) {
                    i += 1;
                }
                let count = i - first;
                i = cst.skip(i);
                if !count.is_power_of_two()
                    || *level.get_or_insert(count) != count
                    || params.fields.len() >= 9
                    || cst.tokens.get(i).is_none_or(|t| {
                        t.range.end > range.end
                            || source.as_bytes()[t.range.start] != b'1' + params.fields.len() as u8
                    })
                {
                    return Self::Unknown;
                }
                params.fields.push(Vec::new());
                i += 1;
            } else {
                if matches!(
                    t.kind,
                    Kind::Error | Kind::Verbatim | Kind::Open | Kind::Close
                ) {
                    return Self::Unknown;
                }
                let field = params.fields.last_mut().unwrap_or(&mut params.prefix);
                field.push(Literal(t.kind, source[t.range.clone()].into()));
            }
        }
        Self::Parameters(params)
    }

    pub fn branches(&self, suffix: &str) -> Self {
        match self {
            Self::Parameters(params) => {
                let mut p = params.clone();
                p.fields.extend((0..suffix.len()).map(|_| Vec::new()));
                Self::Parameters(p)
            }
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
        let last = params.fields.last().filter(|field| !field.is_empty())?;
        let mut i = cst.index(start);
        let mut parameter = false;
        let mut budget = 65536usize;
        while let Some(t) = cst.tokens.get(i).filter(|t| t.range.end <= limit) {
            budget = budget.checked_sub(last.len())?;
            if matches!(t.kind, Kind::Error | Kind::Close | Kind::Verbatim)
                || matches!(t.control(source), Some("ExplSyntaxOn" | "ExplSyntaxOff"))
            {
                break;
            }
            parameter |= t.kind == Kind::Parameter;
            if parameter && let Some(end) = match_at(&source[..limit], cst, i, last) {
                return Some(end);
            }
            i = cst.after_group(i).unwrap_or(i + 1);
        }
        None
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
                let mut cursor = start;
                if !params.prefix.is_empty() {
                    cursor = match_at(text, cst, cst.index(cursor), &params.prefix)?;
                }
                let aligned = signature.len() == params.fields.len();
                for (index, delimiter) in params.fields.iter().enumerate() {
                    let mut i = cst.skip(cst.index(cursor));
                    if delimiter.is_empty() {
                        while cst.tokens.get(i)?.kind == Kind::Space {
                            i = cst.skip(i + 1);
                        }
                    }
                    let at = cst.tokens.get(i)?.range.start;
                    if at >= limit {
                        return None;
                    }
                    let (kind, end) = if delimiter.is_empty() {
                        let end = cst.argument_end(text, at)?;
                        cursor = end;
                        let kind = match signature.as_bytes().get(index).filter(|_| aligned) {
                            Some(b'N') => ArgumentKind::Token,
                            Some(b'V') => ArgumentKind::Value,
                            Some(b'T' | b'F') => ArgumentKind::Branch,
                            _ => ArgumentKind::General,
                        };
                        (kind, end)
                    } else {
                        let mut budget = 65536usize;
                        let end = loop {
                            let token = cst.tokens.get(i)?;
                            budget = budget.checked_sub(delimiter.len())?;
                            if token.range.end > limit
                                || matches!(token.kind, Kind::Error | Kind::Close | Kind::Verbatim)
                                || matches!(
                                    token.control(source),
                                    Some("ExplSyntaxOff" | "ExplSyntaxOn")
                                )
                            {
                                return None;
                            }
                            if let Some(next) = match_at(text, cst, i, delimiter) {
                                cursor = next;
                                let mut end = i;
                                while end > 0
                                    && cst.tokens[end - 1].trivia()
                                    && cst.tokens[end - 1].range.start >= at
                                {
                                    end -= 1;
                                }
                                break cst.tokens[end].range.start;
                            }
                            i = cst.skip(cst.after_group(i).unwrap_or(i + 1));
                        };
                        (ArgumentKind::Delimited, end)
                    };
                    arguments.push(Argument {
                        range: at..end,
                        kind,
                        strategy: if aligned {
                            Strategy::from_spec(signature.as_bytes()[index])
                        } else {
                            Strategy::Literal
                        },
                    });
                }
                cursor
            }
        };
        Some(Call {
            name,
            base,
            signature,
            arguments,
            fixed_spelling: matches!(self,Self::Parameters(p) if !p.prefix.is_empty()),
            end,
        })
    }
}

fn match_at(text: &str, cst: &Cst, mut i: usize, delimiter: &[Literal]) -> Option<usize> {
    let mut end = None;
    for Literal(kind, spelling) in delimiter {
        i = cst.skip(i);
        let t = cst.tokens.get(i)?;
        if t.range.end > text.len()
            || t.kind != *kind
            || (*kind != Kind::Space && text[t.range.clone()] != *spelling)
        {
            return None;
        }
        end = Some(t.range.end);
        i += 1;
    }
    end
}

// Only unambiguous forward declarations are eligible for delayed code.
#[derive(Default)]
pub(crate) struct Shapes(HashMap<String, (usize, Reader)>);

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
                        .map(|(_, reader)| reader.clone())
                        .unwrap_or_else(|| Reader::named(value)),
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
                        *previous = Reader::Unknown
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
