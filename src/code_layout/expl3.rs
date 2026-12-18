//! Structural parser for expl3 function names and their argument signatures.

mod ast;
pub(crate) mod cst;
mod hir;
mod signature;
pub(super) use ast::{Program, Role};
use signature::{Reader, Shapes};
use std::ops::Range;

use crate::{expl3_semantics, syntax, trivia};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ArgumentKind {
    Token,
    Value,
    General,
    Branch,
    Projected,
    Code,
    ParameterText,
    Delimited,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Strategy {
    Literal,
    Construct,
    Variable,
    ConstructedVariable,
    Once,
    Front,
    Expanded,
    Exhaustive,
    Branch(bool),
    Document(usize),
}

impl Strategy {
    fn from_spec(kind: u8) -> Self {
        match kind {
            b'c' => Self::Construct,
            b'V' => Self::Variable,
            b'v' => Self::ConstructedVariable,
            b'o' => Self::Once,
            b'f' => Self::Front,
            b'x' => Self::Expanded,
            b'e' => Self::Exhaustive,
            b'T' | b'F' => Self::Branch(kind == b'T'),
            _ => Self::Literal,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Argument {
    pub(super) kind: ArgumentKind,
    pub(super) strategy: Strategy,
    pub(crate) range: Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call<'a> {
    name: &'a str,
    pub(crate) base: &'a str,
    pub(crate) signature: &'a str,
    pub(crate) arguments: Vec<Argument>,
    pub(crate) end: usize,
    pub(super) fixed_spelling: bool,
}

pub(super) fn is_expl3_name(name: &str) -> bool {
    expl3_semantics::is_function_name(name)
}

fn tex_argument_end(source: &str, start: usize) -> Option<usize> {
    match source.as_bytes().get(start)? {
        b'{' => syntax::balanced_end(source, start, b'{', b'}'),
        b'}' | b'%' => None,
        b'\\' => syntax::command_at(source, start)
            .map(|(name, end)| end - usize::from(name.len() > 1 && name.ends_with('*'))),
        b'#' => {
            let digits = start
                + source.as_bytes()[start..]
                    .iter()
                    .take_while(|&&byte| byte == b'#')
                    .count();
            Some(digits + usize::from(matches!(source.as_bytes().get(digits), Some(b'1'..=b'9'))))
        }
        _ => Some(start + source[start..].chars().next()?.len_utf8()),
    }
}

fn delimited_argument_end(source: &str, mut cursor: usize, delimiter: &str) -> Option<usize> {
    while cursor < source.len() {
        cursor = trivia::skip(source, cursor);
        if let Some((name, end)) = syntax::command_at(source, cursor) {
            let token = syntax::unstarred(name);
            if token == delimiter {
                return Some(end - (name.len() - token.len()));
            }
            if matches!(token, "ExplSyntaxOff" | "ExplSyntaxOn") {
                return None;
            }
            cursor = end;
        } else {
            cursor = tex_argument_end(source, cursor)?;
        }
    }
    None
}

pub(super) fn document_header<'s>(
    source: &'s str,
    name: &str,
    end: usize,
) -> Option<(&'s str, &'s str, usize)> {
    if !matches!(
        name,
        "NewDocumentCommand"
            | "DeclareDocumentCommand"
            | "RenewDocumentCommand"
            | "ProvideDocumentCommand"
    ) {
        return None;
    }
    let start = trivia::skip(source, end);
    let grouped = source[start..].starts_with('{');
    let (target, finish) =
        syntax::command_at(source, trivia::skip(source, start + usize::from(grouped)))?;
    let mut at = trivia::skip(source, finish);
    if grouped {
        if !source[at..].starts_with('}') {
            return None;
        }
        at = trivia::skip(source, at + 1);
    }
    let finish = syntax::balanced_end(source, at, b'{', b'}')?;
    Some((target, &source[at + 1..finish - 1], finish))
}

fn rule_end(source: &str, mut cursor: usize) -> Option<usize> {
    loop {
        let start = trivia::skip(source, cursor);
        let Some(key) = ["height", "width", "depth"]
            .into_iter()
            .find(|key| source[start..].starts_with(key))
        else {
            return Some(cursor);
        };
        let at = trivia::skip(source, start + key.len());
        let at = at + source[at..].bytes().take_while(|&b| b == b'~').count();
        cursor = syntax::dimension_operand_end(source, at)?;
        cursor += source[cursor..].bytes().take_while(|&b| b == b'~').count();
    }
}

pub fn parse_call<'a>(source: &str, name: &'a str, command_end: usize) -> Option<Call<'a>> {
    let plain = syntax::unstarred(name);
    let command_end = command_end.checked_sub(name.len() - plain.len())?;
    source.get(command_end..)?;
    read_builtin(source, plain, command_end, None)
}

fn read_builtin<'a>(
    source: &str,
    name: &'a str,
    command_end: usize,
    tokens: Option<&cst::Cst>,
) -> Option<Call<'a>> {
    let (base, signature) = expl3_semantics::split_name(name)?;
    let mut arguments = Vec::with_capacity(signature.len());
    let mut cursor = command_end;
    for kind in signature.bytes() {
        if kind == b'w' && prefix_only(name) {
            break;
        }
        let start = match tokens {
            Some(cst) => cst.argument_start(cursor, source.len())?,
            None => trivia::skip(source, cursor),
        };
        let (argument_kind, end) = if kind == b'D' {
            match name {
                "tex_vss:D" | "tex_hss:D" | "tex_savepos:D" | "tex_lastxpos:D"
                | "tex_lastypos:D" | "tex_relax:D" => break,
                "tex_hrule:D" | "tex_vrule:D" => {
                    let end = rule_end(source, cursor)?;
                    if end == cursor {
                        break;
                    }
                    (ArgumentKind::Delimited, end)
                }
                _ => return None,
            }
        } else if name == "exp_after:wN" {
            if matches!(source.as_bytes().get(start), Some(b'{' | b'}')) {
                return None;
            }
            (ArgumentKind::Token, tex_argument_end(source, start)?)
        } else if kind == b'w' {
            let end = match name {
                "use_none_delimit_by_q_stop:w" | "use_i_delimit_by_q_stop:nw" => {
                    delimited_argument_end(source, start, "q_stop")?
                }
                "prettye:w" | "prettye:nw" | "prettye:nnw" | "prettye:nnnw" => {
                    delimited_argument_end(source, start, "prettystop")?
                }
                "exp_after:w" => {
                    let first = tex_argument_end(source, start)?;
                    let second = trivia::skip(source, first);
                    if source[start..].starts_with('{') || source[second..].starts_with('{') {
                        return None;
                    }
                    tex_argument_end(source, second)?
                }
                _ => syntax::test_operand_end(source, name, cursor)?,
            };
            if end <= start {
                return None;
            }
            (ArgumentKind::Delimited, end)
        } else if kind == b'p' {
            (
                ArgumentKind::ParameterText,
                syntax::parameter_text_end(source, start)?,
            )
        } else {
            let end = match tokens {
                Some(cst) => cst.argument_end(source, start)?,
                None => tex_argument_end(source, start)?,
            };
            let argument_kind = match kind {
                b'N' => ArgumentKind::Token,
                b'V' => ArgumentKind::Value,
                b'T' | b'F' => ArgumentKind::Branch,
                _ => ArgumentKind::General,
            };
            (argument_kind, end)
        };
        arguments.push(Argument {
            kind: argument_kind,
            strategy: Strategy::from_spec(kind),
            range: start..end,
        });
        cursor = end;
    }

    Some(Call {
        name,
        base,
        signature,
        arguments,
        end: cursor,
        fixed_spelling: false,
    })
}

pub fn is_code_argument(call: &Call, slot: usize) -> bool {
    matches!(
        call.arguments[slot].kind,
        ArgumentKind::Code | ArgumentKind::Branch
    ) || expl3_semantics::is_code_argument(call.base, call.signature, slot, call.arguments.len())
}

fn prefix_only(name: &str) -> bool {
    matches!(
        name,
        "hbox_set:Nw"
            | "hbox_gset:Nw"
            | "vbox_set:Nw"
            | "vbox_gset:Nw"
            | "hbox_set:cw"
            | "hbox_gset:cw"
            | "vbox_set:cw"
            | "vbox_gset:cw"
            | "pdfannot_link_goto_begin:nw"
    )
}
