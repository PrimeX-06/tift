//! Lossless leaves and matching group boundaries. Offsets always index the original bytes.

use crate::syntax;
use std::{collections::HashMap, ops::Range};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Word,
    Symbol,
    Open,
    Close,
    Parameter,
    Character(u8),
    Space,
    Ignored,
    Newline,
    Comment,
    Verbatim,
    Error,
}

#[derive(Debug)]
pub(crate) struct Token {
    pub range: Range<usize>,
    pub kind: Kind,
    pub expl3: bool,
}

impl Token {
    pub fn trivia(&self) -> bool {
        matches!(self.kind, Kind::Ignored | Kind::Comment | Kind::Newline)
    }

    pub fn control<'s>(&self, source: &'s str) -> Option<&'s str> {
        if !matches!(self.kind, Kind::Word | Kind::Symbol) {
            return None;
        }
        let mut chars = source[self.range.clone()].chars();
        chars.next()?;
        Some(chars.as_str())
    }
}

#[derive(Default, Clone)]
struct Codes {
    expl3: bool,
    local: HashMap<char, u8>,
}

impl Codes {
    fn switch(&mut self, active: bool) {
        self.expl3 = active;
        for ch in ['_', ':', '~', ' ', '\t'] {
            self.local.remove(&ch);
        }
    }

    fn get(&self, ch: char) -> u8 {
        if let Some(&value) = self.local.get(&ch) {
            return value;
        }
        match ch {
            ':' | '_' if self.expl3 => 11,
            '~' if self.expl3 => 10,
            ' ' | '\t' if self.expl3 => 9,
            _ => syntax::default_catcode(ch as u32),
        }
    }
}

#[derive(Default)]
pub(crate) struct Cst {
    pub tokens: Vec<Token>,
    pairs: HashMap<usize, usize>,
}

impl Cst {
    // A protected span may merge multiple complete arguments. Recover their
    // outer boundaries only when the ordinary reader accounts for the span.
    pub fn covered_arguments(&self, source: &str, start: usize, call: &super::Call) -> bool {
        let mut covered = false;
        for token in &self.tokens[self.index(start)..self.index(call.end)] {
            if token.kind != Kind::Verbatim {
                continue;
            }
            if token.range.start < start || token.range.end > call.end {
                return false;
            }
            let first = crate::trivia::skip_until(source, token.range.start, token.range.end);
            let whole = call.arguments.iter().any(|a| a.range.start == first)
                && call
                    .arguments
                    .iter()
                    .any(|a| a.range.end == token.range.end);
            // A protected key or pattern may also be strictly inside a
            // balanced group. Its content must stay opaque to the printer.
            let nested = call.arguments.iter().any(|a| {
                a.range.start < token.range.start
                    && token.range.end < a.range.end
                    && source[a.range.clone()].starts_with('{')
            });
            if !whole && !nested {
                return false;
            }
            covered = true;
        }
        covered
    }

    pub fn argument_start(&self, cursor: usize, limit: usize) -> Option<usize> {
        let mut i = self.skip(self.index(cursor));
        while self.tokens.get(i).is_some_and(|t| t.kind == Kind::Space) {
            i = self.skip(i + 1);
        }
        let start = self
            .tokens
            .get(i)
            .map_or(limit, |t| t.range.start.min(limit));
        (start >= cursor).then_some(start)
    }

    pub fn argument_end(&self, text: &str, start: usize) -> Option<usize> {
        let index = self.index(start);
        let token = self.tokens.get(index)?;
        if token.range.end > text.len()
            || matches!(token.control(text), Some("ExplSyntaxOn" | "ExplSyntaxOff"))
        {
            return None;
        }
        let end = match token.kind {
            Kind::Open => self.tokens[self.after_group(index)? - 1].range.end,
            Kind::Verbatim
                if text[start..].starts_with('{')
                    && syntax::balanced_end(text, start, b'{', b'}') == Some(token.range.end) =>
            {
                token.range.end
            }
            Kind::Close | Kind::Error | Kind::Verbatim => return None,
            Kind::Parameter => super::tex_argument_end(text, start)?,
            _ => token.range.end,
        };
        (end <= text.len()).then_some(end)
    }

    pub fn after_group(&self, open: usize) -> Option<usize> {
        self.pairs.get(&open).copied()
    }

    pub fn index(&self, at: usize) -> usize {
        self.tokens.partition_point(|t| t.range.end <= at)
    }

    pub fn skip(&self, mut i: usize) -> usize {
        while self.tokens.get(i).is_some_and(Token::trivia) {
            i += 1;
        }
        i
    }

    pub fn lex(source: &str, implicit: bool, protected: &[Range<usize>]) -> Self {
        let mut cst = Self::default();
        let mut codes = Codes {
            expl3: implicit,
            ..Default::default()
        };
        let mut groups = Vec::new();
        let mut scopes = Vec::<Codes>::new();
        let docstrip = source.contains("\\begin{macrocode");
        let mut blocked = protected.iter().peekable();
        let mut cursor = 0;
        let mut skip_space = true;
        let mut delayed = 0;
        let mut pending = None;
        let mut global = false;
        let mut short_verbs = Vec::new();
        let mut document_verbs = Vec::new();
        while cursor < source.len() {
            let start = cursor;
            if let Some((at, ch, code)) = pending
                && at <= start
            {
                codes.local.insert(ch, code);
                if global {
                    for saved in &mut scopes {
                        saved.local.insert(ch, code);
                    }
                }
                pending = None;
                global = false;
            }
            while blocked.peek().is_some_and(|r| r.end <= start) {
                blocked.next();
            }
            if let Some(r) = blocked.peek().filter(|r| r.start <= start) {
                cursor = r.end;
                cst.tokens.push(Token {
                    range: start..cursor,
                    kind: Kind::Verbatim,
                    expl3: codes.expl3,
                });
                continue;
            }
            let limit = blocked.peek().map_or(source.len(), |r| r.start);
            let ch = source[start..limit].chars().next().unwrap();
            cursor += ch.len_utf8();
            let expl3 = codes.expl3;
            if short_verbs.contains(&ch)
                && let Some(stop) = source[cursor..limit].find([ch, '\r', '\n'])
                && source[cursor + stop..limit].starts_with(ch)
            {
                cursor += stop + ch.len_utf8();
                cst.tokens.push(Token {
                    range: start..cursor,
                    kind: Kind::Verbatim,
                    expl3,
                });
                skip_space = false;
                continue;
            }
            let kind = match codes.get(ch) {
                0 if cursor == limit => Kind::Error,
                0 => {
                    let begin = cursor;
                    let mut chars = source[cursor..limit].chars();
                    let first = chars.next().unwrap();
                    cursor += first.len_utf8();
                    let word = codes.get(first) == 11;
                    if word {
                        for c in chars.take_while(|&c| codes.get(c) == 11) {
                            cursor += c.len_utf8();
                        }
                    }
                    let name = &source[begin..cursor];
                    if start >= delayed && pending.is_none() {
                        match name {
                            "AtBeginDocument" => {
                                let open = crate::trivia::skip_until(source, cursor, limit);
                                if let Some(end) =
                                    syntax::balanced_end(&source[..limit], open, b'{', b'}')
                                {
                                    let at = crate::trivia::skip_until(source, open + 1, end);
                                    if let Some((verb, start)) =
                                        syntax::command_at(&source[..end], at)
                                        && let Some((ch, true, _)) =
                                            syntax::short_verbatim_declaration(
                                                &source[..end],
                                                verb,
                                                start,
                                            )
                                    {
                                        document_verbs.push(ch);
                                    }
                                    delayed = end;
                                }
                            }
                            "begin"
                                if !document_verbs.is_empty()
                                    && syntax::env_after_command(
                                        &source[..limit],
                                        name,
                                        cursor,
                                    )
                                    .is_some_and(|(env, _, _)| env == "document") =>
                            {
                                short_verbs.append(&mut document_verbs);
                            }
                            "ExplSyntaxOn" => codes.switch(true),
                            "ProvidesExplPackage" | "ProvidesExplFile" | "ProvidesExplClass" => {
                                codes.switch(true);
                                codes.local.insert('@', 11);
                            }
                            "ExplSyntaxOff" => codes.switch(false),
                            "makeatletter" => {
                                codes.local.insert('@', 11);
                            }
                            "makeatother" => {
                                codes.local.insert('@', 12);
                            }
                            "begingroup" | "group_begin:" => scopes.push(codes.clone()),
                            "endgroup" | "group_end:" => {
                                if let Some(saved) = scopes.pop() {
                                    codes = saved;
                                }
                            }
                            "global" => global = true,
                            "verb" | "Verb" | "lstinline" => {
                                if let Some(end) =
                                    syntax::inline_end(&source[..limit], name, cursor)
                                {
                                    cst.tokens.push(Token {
                                        range: start..end,
                                        kind: Kind::Verbatim,
                                        expl3,
                                    });
                                    cursor = end;
                                    continue;
                                }
                            }
                            _ if name == "catcode" || name.starts_with("char_set_catcode_") => {
                                if let Some((ch, code, at)) =
                                    syntax::catcode_assignment(&source[..limit], name, cursor, true)
                                    && let Some(ch) = char::from_u32(ch)
                                {
                                    pending = Some((at, ch, code));
                                }
                            }
                            _ => {
                                global = false;
                                if let Some((ch, add, _)) = syntax::short_verbatim_declaration(
                                    &source[..limit],
                                    name,
                                    cursor,
                                ) {
                                    if add {
                                        short_verbs.push(ch);
                                    } else {
                                        short_verbs.retain(|&delim| delim != ch);
                                    }
                                }
                                delayed = syntax::delayed_data_end(source, name, cursor)
                                    .or_else(|| syntax::let_declaration_end(source, name, cursor))
                                    .or_else(|| {
                                        crate::expl3_semantics::stored_arguments(
                                            source, name, cursor,
                                        )
                                        .map(|r| r.end)
                                    })
                                    .unwrap_or(cursor);
                            }
                        }
                    }
                    if word { Kind::Word } else { Kind::Symbol }
                }
                1 => {
                    groups.push(cst.tokens.len());
                    scopes.push(codes.clone());
                    Kind::Open
                }
                2 => {
                    if let Some(open) = groups.pop() {
                        cst.pairs.insert(open, cst.tokens.len() + 1);
                        if let Some(saved) = scopes.pop() {
                            codes = saved;
                        }
                        Kind::Close
                    } else {
                        Kind::Error
                    }
                }
                5 => {
                    if ch == '\r' && source[cursor..limit].starts_with('\n') {
                        cursor += 1;
                    }
                    if skip_space || expl3 {
                        Kind::Newline
                    } else {
                        Kind::Space
                    }
                }
                6 => Kind::Parameter,
                9 => Kind::Ignored,
                10 if skip_space => Kind::Ignored,
                10 => Kind::Space,
                14 => {
                    cursor += source[cursor..limit]
                        .find(['\r', '\n'])
                        .unwrap_or(limit - cursor);
                    if docstrip
                        && (start == 0 || source[..start].ends_with('\n'))
                        && let Some((_, code)) = source[start..cursor]
                            .strip_prefix("%<")
                            .and_then(|line| line.split_once('>'))
                        && let Some((command, _)) = syntax::command_at(code.trim_start(), 0)
                    {
                        match command {
                            "ProvidesExplClass" | "ProvidesExplPackage" | "ProvidesExplFile" => {
                                codes.switch(true);
                                codes.local.insert('@', 11);
                            }
                            "ExplSyntaxOn" => codes.switch(true),
                            "ExplSyntaxOff" => codes.switch(false),
                            _ => {}
                        }
                    }
                    Kind::Comment
                }
                15 => Kind::Error,
                code => Kind::Character(code),
            };
            if kind != Kind::Ignored {
                skip_space = matches!(
                    kind,
                    Kind::Word | Kind::Comment | Kind::Newline | Kind::Space
                );
            }
            cst.tokens.push(Token {
                range: start..cursor,
                kind,
                expl3,
            });
        }
        for open in groups {
            cst.tokens[open].kind = Kind::Error;
        }
        cst
    }
}
