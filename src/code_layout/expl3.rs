//! Structural parser for expl3 function names and their argument signatures.

use std::ops::Range;

use crate::{expl3_semantics, syntax, trivia};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ArgumentKind {
    Token,
    Value,
    General,
    Branch,
    ParameterText,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Argument {
    pub(super) kind: ArgumentKind,
    pub(crate) range: Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call<'a> {
    name: &'a str,
    pub(crate) base: &'a str,
    pub(crate) signature: &'a str,
    pub(crate) arguments: Vec<Argument>,
    pub(crate) end: usize,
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

pub fn parse_call<'a>(source: &str, name: &'a str, command_end: usize) -> Option<Call<'a>> {
    let (base, signature) = expl3_semantics::split_name(name)?;
    if signature.bytes().any(|kind| matches!(kind, b'w' | b'D')) {
        return None;
    }

    let mut arguments = Vec::with_capacity(signature.len());
    let mut cursor = command_end;
    for kind in signature.bytes() {
        let start = trivia::skip(source, cursor);
        let (argument_kind, end) = if kind == b'p' {
            (
                ArgumentKind::ParameterText,
                syntax::parameter_text_end(source, start)?,
            )
        } else {
            let end = tex_argument_end(source, start)?;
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
    })
}

pub fn is_code_argument(call: &Call, slot: usize, _kind: u8) -> bool {
    expl3_semantics::is_code_argument(call.base, call.signature, slot, call.arguments.len())
}
