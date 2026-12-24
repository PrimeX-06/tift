//! Lossless TeX leaves in source order. Byte ranges refer to the input of
//! [`Cst::lex`]; delimiter links and scope boundaries use token indices.

use crate::syntax;
use std::{borrow::Cow, collections::HashMap, ops::Range, rc::Rc};

/// Lexical category of a TeX source leaf.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Control sequence whose name consists of letters.
    Word,
    /// Control sequence formed by escaping a single nonletter.
    Symbol,
    /// Opening group delimiter.
    Open,
    /// Closing group delimiter.
    Close,
    /// Macro parameter marker.
    Parameter,
    /// Character with its numeric category code.
    Character(u8),
    /// Whitespace that supplies a space token.
    Space,
    /// Source text skipped by the input processor.
    Ignored,
    /// Physical line ending retained as a separate leaf.
    Newline,
    /// Comment including its leading marker.
    Comment,
    /// Opaque text preserved as a single leaf.
    Verbatim,
    /// Malformed input retained for reconstruction.
    Error,
}

/// How the input processor treats a whitespace leaf.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpaceRole {
    /// A space token, including an expl3 tilde.
    Space,
    /// A space read as a control symbol.
    ControlSpace,
    /// An end of line that supplies a space token.
    EndLineSpace,
    /// An empty line that supplies a paragraph break.
    Paragraph,
    /// Catcode 9 or an end of line suppressed by expl3 mode.
    Ignored,
    /// Leading whitespace, repeated spaces or whitespace after a control word.
    Skipped,
    /// Physical line ending consumed by a comment.
    CommentEnd,
}

/// Syntax switches in effect when a leaf was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mode {
    /// Whether expl3 syntax was active.
    pub expl3: bool,
    /// Whether `@` was a letter in control words.
    pub at_letter: bool,
}

/// One leaf of the original input, including its lexical context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    /// Half-open byte range in the original source.
    pub range: Range<usize>,
    /// Lexical category assigned by the reader.
    pub kind: Kind,
    /// Whether expl3 syntax was active at the start of this leaf.
    pub expl3: bool,
    at_letter: bool,
    code: Option<u8>,
    space: Option<SpaceRole>,
    scope: usize,
}

impl Token {
    /// Catcode of the leading character at read time. Opaque spans have none.
    #[must_use]
    pub const fn catcode(&self) -> Option<u8> {
        self.code
    }

    /// Returns the whitespace interpretation, if any.
    #[must_use]
    pub const fn space_role(&self) -> Option<SpaceRole> {
        self.space
    }

    /// Returns the syntax switches used to read this leaf.
    #[must_use]
    pub const fn mode(&self) -> Mode {
        Mode {
            expl3: self.expl3,
            at_letter: self.at_letter,
        }
    }

    /// Slices the original spelling from the source used to build the tree.
    #[must_use]
    pub fn text<'s>(&self, source: &'s str) -> &'s str {
        &source[self.range.clone()]
    }

    /// Returns whether the reader can skip this leaf as trivia.
    #[must_use]
    pub fn trivia(&self) -> bool {
        matches!(self.kind, Kind::Ignored | Kind::Comment | Kind::Newline)
            && self.space != Some(SpaceRole::Paragraph)
    }

    /// Returns the control sequence name without its escape character.
    #[must_use]
    pub fn control<'s>(&self, source: &'s str) -> Option<&'s str> {
        if !matches!(self.kind, Kind::Word | Kind::Symbol) {
            return None;
        }
        let mut chars = self.text(source).chars();
        chars.next()?;
        Some(chars.as_str())
    }
}

/// Delimiter family that establishes a lexical scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeKind {
    /// Group delimited by characters with category codes 1 and 2.
    Group,
    /// Group opened by a command such as `\begingroup`.
    Explicit,
}

/// A lexical group, including its delimiters. Parent points to the outer opener.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    /// Delimiter family of this scope.
    pub kind: ScopeKind,
    /// Token index of the opening delimiter.
    pub open: usize,
    /// Token index of the matching closer, if present.
    pub close: Option<usize>,
    /// Opening token index of the enclosing scope, if any.
    pub parent: Option<usize>,
}

/// Reason the lexer recorded a diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// Escape character at the end of input.
    DanglingEscape,
    /// Character with the invalid category code.
    InvalidCharacter,
    /// Closer without a matching opener of this kind.
    UnexpectedClose(ScopeKind),
    /// Opener without a matching closer of this kind.
    Unclosed(ScopeKind),
    /// Verbatim input with no closing delimiter.
    UnterminatedVerbatim,
}

/// Lexical diagnostic tied to a source leaf.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LexError {
    /// Token index associated with the diagnostic.
    pub index: usize,
    /// Half-open byte range of the affected source.
    pub range: Range<usize>,
    /// Reason for the diagnostic.
    pub kind: ErrorKind,
}

#[derive(Default, Clone)]
struct Codes {
    expl3: bool,
    at_letter: bool,
    local: Rc<HashMap<char, u8>>,
}

impl Codes {
    fn mode_command(&mut self, name: &str) -> bool {
        match name {
            "ExplSyntaxOn" => self.switch(true),
            "ProvidesExplClass" | "ProvidesExplPackage" | "ProvidesExplFile" => {
                self.switch(true);
                self.set('@', 11);
            }
            "ExplSyntaxOff" => self.switch(false),
            _ => return false,
        }
        true
    }

    fn switch(&mut self, active: bool) {
        self.expl3 = active;
        for ch in ['_', ':', '~', ' ', '\t'] {
            Rc::make_mut(&mut self.local).remove(&ch);
        }
    }

    fn set(&mut self, ch: char, code: u8) {
        if ch == '@' {
            self.at_letter = code == 11;
        }
        Rc::make_mut(&mut self.local).insert(ch, code);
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

/// Lossless TeX syntax tree with lexical scopes and diagnostics.
#[derive(Debug, Default, Clone)]
pub struct Cst {
    /// Source leaves in input order, including trivia and malformed text.
    pub tokens: Vec<Token>,
    scopes: Vec<Scope>,
    comments: Vec<usize>,
    errors: Vec<LexError>,
}

impl Cst {
    /// Find the leaf containing a byte, including a continuation byte of UTF-8.
    #[must_use]
    pub fn token_at(&self, byte: usize) -> Option<&Token> {
        self.tokens.get(self.index(byte))
    }

    /// Returns the syntax switches for the leaf containing this byte.
    pub fn mode_at(&self, byte: usize) -> Option<Mode> {
        self.token_at(byte).map(Token::mode)
    }

    /// Returns the innermost lexical scope at this byte, if any.
    #[must_use]
    pub fn scope_at(&self, byte: usize) -> Option<&Scope> {
        self.scope(self.index(byte))
    }

    /// The innermost lexical scope of a token, or None at top level.
    #[must_use]
    pub fn scope(&self, index: usize) -> Option<&Scope> {
        self.scopes.get(self.tokens.get(index)?.scope)
    }

    /// Returns lexical scopes in opening order.
    #[must_use]
    pub fn scopes(&self) -> &[Scope] {
        &self.scopes
    }

    /// Partner of either delimiter of a group or explicit scope.
    #[must_use]
    pub fn matching(&self, index: usize) -> Option<usize> {
        let scope = self.scope(index)?;
        if scope.open == index {
            scope.close
        } else {
            (scope.close == Some(index)).then_some(scope.open)
        }
    }

    /// Iterates over comment leaves in source order.
    pub fn comments(&self) -> impl ExactSizeIterator<Item = &Token> {
        self.comments.iter().map(|&index| &self.tokens[index])
    }

    /// Returns the diagnostics collected while lexing.
    #[must_use]
    pub fn errors(&self) -> &[LexError] {
        &self.errors
    }

    /// Original spelling including whitespace, comments and malformed leaves.
    #[must_use]
    pub fn reconstruct(&self, source: &str) -> String {
        self.tokens.iter().map(|token| token.text(source)).collect()
    }

    /// Skips trivia and spaces from a byte cursor, capping the result at the byte limit.
    #[must_use]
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

    /// Exclusive end of a braced argument, in token indices.
    #[must_use]
    pub fn after_group(&self, open: usize) -> Option<usize> {
        if self.tokens.get(open)?.kind != Kind::Open {
            return None;
        }
        Some(self.matching(open)? + 1)
    }

    /// Token containing this byte, or the token count at and beyond EOF.
    #[must_use]
    pub fn index(&self, at: usize) -> usize {
        self.tokens.partition_point(|t| t.range.end <= at)
    }

    /// Advances a token index past consecutive trivia leaves.
    pub fn skip(&self, mut i: usize) -> usize {
        while self.tokens.get(i).is_some_and(Token::trivia) {
            i += 1;
        }
        i
    }

    /// Tokenize a UTF-8 source with optional initial expl3 syntax. Protected
    /// ranges are opaque and cannot install lexical changes. Unordered or
    /// overlapping ranges are normalized and clipped to whole characters.
    #[must_use]
    pub fn lex(source: &str, implicit_expl3: bool, protected: &[Range<usize>]) -> Self {
        let protected = protected_ranges(source, protected);
        let mut lexer = Lexer::default();
        lexer.codes.expl3 = implicit_expl3;
        lexer.docstrip = source.contains("\\begin{macrocode");
        let mut cursor = 0;
        for range in protected.iter() {
            lexer.scan(source, cursor..range.start);
            lexer.apply_pending(range.start);
            let token = lexer.token(range.clone(), Kind::Verbatim, None);
            lexer.cst.tokens.push(token);
            cursor = range.end;
        }
        lexer.scan(source, cursor..source.len());
        while !lexer.stack.is_empty() {
            lexer.unclosed();
        }
        lexer.cst.errors.sort_unstable_by_key(|error| error.index);
        lexer.cst
    }
}

fn protected_ranges<'a>(source: &str, ranges: &'a [Range<usize>]) -> Cow<'a, [Range<usize>]> {
    let mut end = 0;
    if ranges.iter().all(|range| {
        let valid = end <= range.start && !range.is_empty() && source.get(range.clone()).is_some();
        end = range.end;
        valid
    }) {
        return Cow::Borrowed(ranges);
    }
    let mut normalized = ranges
        .iter()
        .filter(|range| !range.is_empty() && range.start < source.len())
        .map(|range| source.floor_char_boundary(range.start)..source.ceil_char_boundary(range.end))
        .collect();
    crate::ranges::merge_ranges(&mut normalized);
    Cow::Owned(normalized)
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum LineState {
    #[default]
    NewLine,
    MidLine,
    Skipping,
    Comment,
}

struct Frame {
    scope: usize,
    saved: Codes,
}

#[derive(Default)]
struct Lexer {
    cst: Cst,
    codes: Codes,
    stack: Vec<Frame>,
    line: LineState,
    docstrip: bool,
    delayed: usize,
    pending: Option<(usize, char, u8)>,
    global: bool,
    short_verbs: Vec<char>,
    document_verbs: Vec<char>,
}

impl Lexer {
    fn token(&self, range: Range<usize>, kind: Kind, code: Option<u8>) -> Token {
        Token {
            range,
            kind,
            code,
            space: None,
            expl3: self.codes.expl3,
            at_letter: self.codes.at_letter,
            scope: self.stack.last().map_or(usize::MAX, |frame| frame.scope),
        }
    }

    fn error(&mut self, token: &Token, kind: ErrorKind) {
        self.cst.errors.push(LexError {
            index: self.cst.tokens.len(),
            range: token.range.clone(),
            kind,
        });
    }

    fn open(&mut self, token: &mut Token, kind: ScopeKind) {
        let parent = self.cst.scopes.get(token.scope).map(|scope| scope.open);
        token.scope = self.cst.scopes.len();
        self.cst.scopes.push(Scope {
            kind,
            open: self.cst.tokens.len(),
            close: None,
            parent,
        });
        self.stack.push(Frame {
            scope: token.scope,
            saved: self.codes.clone(),
        });
    }

    fn unclosed(&mut self) {
        let frame = self.stack.pop().unwrap();
        let scope = &self.cst.scopes[frame.scope];
        let token = &mut self.cst.tokens[scope.open];
        if scope.kind == ScopeKind::Group {
            token.kind = Kind::Error;
        }
        self.cst.errors.push(LexError {
            index: scope.open,
            range: token.range.clone(),
            kind: ErrorKind::Unclosed(scope.kind),
        });
        self.codes = frame.saved;
    }

    fn close(&mut self, token: &mut Token, kind: ScopeKind) {
        // An unmatched explicit scope cannot consume a closing argument brace.
        if kind == ScopeKind::Group {
            while self
                .stack
                .last()
                .is_some_and(|frame| self.cst.scopes[frame.scope].kind == ScopeKind::Explicit)
            {
                self.unclosed();
            }
        }
        if let Some(frame) = self
            .stack
            .pop_if(|frame| self.cst.scopes[frame.scope].kind == kind)
        {
            token.scope = frame.scope;
            self.cst.scopes[frame.scope].close = Some(self.cst.tokens.len());
            self.codes = frame.saved;
        } else {
            self.error(token, ErrorKind::UnexpectedClose(kind));
            if kind == ScopeKind::Group {
                token.kind = Kind::Error;
            }
        }
    }

    fn apply_pending(&mut self, start: usize) {
        if let Some((_, ch, code)) = self.pending.take_if(|(at, _, _)| *at <= start) {
            self.codes.set(ch, code);
            if self.global {
                for frame in &mut self.stack {
                    frame.saved.set(ch, code);
                }
                self.global = false;
            }
        }
    }

    fn scan(&mut self, document: &str, range: Range<usize>) {
        let mut cursor = range.start;
        let source = &document[..range.end];
        while cursor < source.len() {
            self.apply_pending(cursor);
            let ch = source[cursor..].chars().next().unwrap();
            let end = cursor + ch.len_utf8();
            let code = self.codes.get(ch);
            let mut token = self.token(cursor..end, Kind::Character(code), Some(code));
            if self.short_verbs.contains(&ch)
                && let Some(stop) = crate::packages::code::delimited_end(source, end, ch)
            {
                token.kind = Kind::Verbatim;
                token.code = None;
                token.range.end = stop;
            } else {
                match code {
                    0 => self.control(document, source, &mut token),
                    1 => {
                        token.kind = Kind::Open;
                        self.open(&mut token, ScopeKind::Group);
                    }
                    2 => {
                        token.kind = Kind::Close;
                        self.close(&mut token, ScopeKind::Group);
                    }
                    5 => {
                        if ch == '\r' && source[end..].starts_with('\n') {
                            token.range.end += 1;
                        }
                        let role = match self.line {
                            LineState::Comment => SpaceRole::CommentEnd,
                            _ if token.expl3 => SpaceRole::Ignored,
                            LineState::NewLine => SpaceRole::Paragraph,
                            LineState::Skipping => SpaceRole::Skipped,
                            LineState::MidLine => SpaceRole::EndLineSpace,
                        };
                        token.space = Some(role);
                        token.kind = if role == SpaceRole::EndLineSpace {
                            Kind::Space
                        } else {
                            Kind::Newline
                        };
                    }
                    6 => token.kind = Kind::Parameter,
                    9 => {
                        token.kind = Kind::Ignored;
                        token.space = Some(SpaceRole::Ignored);
                    }
                    10 if self.line == LineState::MidLine => {
                        token.kind = Kind::Space;
                        token.space = Some(SpaceRole::Space);
                    }
                    10 => {
                        token.kind = Kind::Ignored;
                        token.space = Some(SpaceRole::Skipped);
                    }
                    14 => self.comment(source, &mut token),
                    15 => {
                        token.kind = Kind::Error;
                        self.error(&token, ErrorKind::InvalidCharacter);
                    }
                    _ => {}
                }
            }
            self.line = match token.kind {
                Kind::Ignored => self.line,
                Kind::Comment => LineState::Comment,
                Kind::Newline => LineState::NewLine,
                Kind::Space if code == 5 => LineState::NewLine,
                Kind::Space | Kind::Word => LineState::Skipping,
                Kind::Symbol if token.space.is_some() => LineState::Skipping,
                _ => LineState::MidLine,
            };
            cursor = token.range.end;
            self.cst.tokens.push(token);
        }
    }

    fn comment(&mut self, source: &str, token: &mut Token) {
        token.kind = Kind::Comment;
        self.cst.comments.push(self.cst.tokens.len());
        let tail = &source[token.range.end..];
        token.range.end += tail.find(['\r', '\n']).unwrap_or(tail.len());
        if self.docstrip
            && (token.range.start == 0 || source[..token.range.start].ends_with('\n'))
            && let Some((_, code)) = token
                .text(source)
                .strip_prefix("%<")
                .and_then(|line| line.split_once('>'))
            && let Some((name, _)) = syntax::command_at(code.trim_start(), 0)
        {
            self.codes.mode_command(name);
        }
    }

    fn control(&mut self, document: &str, source: &str, token: &mut Token) {
        let begin = token.range.end;
        let mut chars = source[begin..].chars();
        let Some(first) = chars.next() else {
            token.kind = Kind::Error;
            self.error(token, ErrorKind::DanglingEscape);
            return;
        };
        token.range.end += first.len_utf8();
        let first_code = self.codes.get(first);
        if first_code == 11 {
            token.kind = Kind::Word;
            for ch in chars.take_while(|&ch| self.codes.get(ch) == 11) {
                token.range.end += ch.len_utf8();
            }
        } else {
            token.kind = Kind::Symbol;
            if first_code == 10 {
                token.space = Some(SpaceRole::ControlSpace);
            }
        }
        if token.range.start < self.delayed || self.pending.is_some() {
            return;
        }
        let cursor = token.range.end;
        let name = &source[begin..cursor];
        let global = std::mem::take(&mut self.global);
        match name {
            "AtBeginDocument" => {
                let open = crate::trivia::skip(document, cursor);
                if let Some(end) = syntax::balanced_end(document, open, b'{', b'}') {
                    let visible = end.min(source.len());
                    if open < visible
                        && let Some((verb, start)) = syntax::command_at(
                            &source[..visible],
                            crate::trivia::skip_until(source, open + 1, visible),
                        )
                        && let Some((ch, true, _)) =
                            syntax::short_verbatim_declaration(&source[..visible], verb, start)
                    {
                        self.document_verbs.push(ch);
                    }
                    self.delayed = end;
                }
            }
            "begin"
                if !self.document_verbs.is_empty()
                    && syntax::env_after_command(source, name, cursor)
                        .is_some_and(|(env, _, _)| env == "document") =>
            {
                self.short_verbs.append(&mut self.document_verbs);
            }
            _ if self.codes.mode_command(name) => {}
            "makeatletter" => self.codes.set('@', 11),
            "makeatother" => self.codes.set('@', 12),
            "begingroup" | "group_begin:" => self.open(token, ScopeKind::Explicit),
            "endgroup" | "group_end:" => self.close(token, ScopeKind::Explicit),
            "global" => self.global = true,
            "verb" | "Verb" | "lstinline" => {
                let after_star =
                    cursor + usize::from(name == "verb" && source[cursor..].starts_with('*'));
                if let Some(end) = syntax::inline_end(source, name, after_star) {
                    token.range.end = end;
                    token.kind = Kind::Verbatim;
                    token.code = None;
                } else if source.len() == document.len()
                    || source[after_star..].contains(['\r', '\n'])
                {
                    self.error(token, ErrorKind::UnterminatedVerbatim);
                }
            }
            _ if name == "catcode" || name.starts_with("char_set_catcode_") => {
                if let Some((ch, code, at)) = syntax::catcode_assignment(source, name, cursor, true)
                    && let Some(ch) = char::from_u32(ch)
                {
                    self.pending = Some((at, ch, code));
                    self.global = global;
                }
            }
            _ => {
                if let Some((ch, add, _)) = syntax::short_verbatim_declaration(source, name, cursor)
                {
                    if add {
                        self.short_verbs.push(ch);
                    } else {
                        self.short_verbs.retain(|&delim| delim != ch);
                    }
                }
                // A stored argument can straddle an opaque span. Its trailing
                // controls must still be read as data after the span ends.
                self.delayed = syntax::delayed_data_end(document, name, cursor)
                    .or_else(|| syntax::let_declaration_end(document, name, cursor))
                    .or_else(|| {
                        crate::expl3_semantics::stored_arguments(document, name, cursor)
                            .map(|r| r.end)
                    })
                    .unwrap_or(cursor);
            }
        }
    }
}
