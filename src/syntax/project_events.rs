use super::{CompiledSyntax, Config, FormatError, Range, TokenKind};
use crate::lexical_index::{LexicalIndex, SourceToken, SourceTokenKind};
use crate::source_model::{ScopeView, SourceModel};

pub struct DeclarationEvent<'a> {
    pub(crate) name: &'a str,
    pub(crate) declaration: crate::source_model::Declaration,
    pub(crate) arguments: Option<usize>,
    pub(crate) optional: bool,
}

impl<'a> DeclarationEvent<'a> {
    pub(crate) fn target(source: &'a str, end: usize, braced: bool) -> Option<(&'a str, usize)> {
        let mut at = super::skip_trivia(source, end);
        if braced && source.as_bytes().get(at) == Some(&b'{') {
            at = super::skip_trivia(source, at + 1);
        }
        super::command_at(source, at)
    }

    pub(crate) fn read(source: &'a str, start: usize, command: &str, end: usize) -> Option<Self> {
        let base = command.trim_end_matches('*');
        let declaration = super::source_command_declaration(source, start, base, end)?;
        let primitive = matches!(base, "def" | "gdef" | "edef" | "xdef");
        let (name, target_end) = Self::target(source, end, !primitive)?;
        if name != declaration.name {
            return None;
        }
        let mut optional = false;
        let arguments = if primitive {
            let parameters = target_end..declaration.body.start.checked_sub(1)?;
            source
                .get(parameters)
                .and_then(super::arguments::undelimited_arity)
        } else if matches!(base, "DeclareRobustCommand" | "DeclareMathOperator") {
            None
        } else {
            declaration.signature.as_ref().and_then(|rule| {
                let Some(shape) = rule.signature.as_deref() else {
                    optional = rule.optional_arguments;
                    return Some(rule.arguments + usize::from(optional));
                };
                optional = !base.ends_with("DocumentCommand") && shape.starts_with('o');
                let required = if optional { &shape[1..] } else { shape };
                required
                    .bytes()
                    .all(|slot| slot == b'm')
                    .then_some(shape.len())
            })
        };
        Some(Self {
            name,
            declaration,
            arguments,
            optional,
        })
    }
}

#[derive(Clone, Copy)]
pub struct ProjectControl<'a> {
    pub(crate) start: usize,
    pub(crate) name: &'a str,
    pub(crate) end: usize,
}

impl<'a> ProjectControl<'a> {
    fn from_token(source: &'a str, token: &SourceToken) -> Option<Self> {
        let start = token.span.start;
        let (name, end) = match token.kind {
            SourceTokenKind::Control => token.control(source).unwrap_or(("", token.span.end)),
            SourceTokenKind::Opaque if source.as_bytes()[start] == b'\\' => {
                super::command_at(source, start).unwrap_or(("", token.span.end))
            }
            _ => return None,
        };
        Some(Self { start, name, end })
    }
}

pub(super) fn projected_controls<'a, 'tokens>(
    source: &'a str,
    ranges: &'tokens [Range<usize>],
    tokens: Option<&'tokens [SourceToken]>,
) -> impl Iterator<Item = ProjectControl<'a>> + 'tokens
where
    'a: 'tokens,
{
    let streamed = tokens
        .is_none()
        .then(|| crate::lexical_index::SourceTokens::new(source, ranges));
    tokens
        .into_iter()
        .flatten()
        .filter_map(move |token| ProjectControl::from_token(source, token))
        .chain(
            streamed
                .into_iter()
                .flatten()
                .filter_map(move |token| ProjectControl::from_token(source, &token)),
        )
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub fn visit_project_controls<'a>(
    source: &'a str,
    controls: Option<&mut dyn Iterator<Item = ProjectControl<'a>>>,
    mut consume: impl FnMut(ProjectControl<'a>) -> usize,
) {
    if let Some(controls) = controls {
        let mut cursor = 0;
        for control in controls {
            if control.start >= cursor {
                cursor = consume(control);
            }
        }
    } else {
        let mut tokens = crate::lexical_index::SourceTokens::new(source, &[]);
        while let Some(token) = tokens.next() {
            if let Some(control) = ProjectControl::from_token(source, &token) {
                tokens.position = consume(control).max(token.span.end);
            }
        }
    }
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub enum BindingOperation<'a> {
    Text(&'a str),
    Read(&'a str),
    Define {
        name: &'a str,
        command: &'a str,
        span: Range<usize>,
        body: Range<usize>,
        conditional: bool,
        global: bool,
        arity: Option<usize>,
    },
    EnterScope,
    LeaveScope,
    Document,
    Unknown,
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
impl<'a> ProjectControl<'a> {
    pub(crate) fn declaration_at(source: &'a str, start: usize) -> Option<BindingOperation<'a>> {
        let (name, end) = super::command_at(source, start)?;
        let control = Self { start, name, end };
        let (event, _) = control.binding_operation(source, None);
        matches!(&event, BindingOperation::Define { .. }).then_some(event)
    }

    pub(crate) fn binding_operation(
        self,
        source: &'a str,
        environment: Option<(&str, bool, usize)>,
    ) -> (BindingOperation<'a>, usize) {
        let Self { start, name, end } = self;
        if let Some(("document", _, finish)) = environment {
            return (BindingOperation::Document, finish);
        }
        match name {
            "begingroup" => (BindingOperation::EnterScope, end),
            "endgroup" => (BindingOperation::LeaveScope, end),
            "documentclass" if source[end..].starts_with("{article}") => {
                (BindingOperation::Document, end + "{article}".len())
            }
            _ if crate::literal_expansion::definition_command(name.trim_end_matches('*')) => {
                let Some(event) = DeclarationEvent::read(source, start, name, end) else {
                    return (BindingOperation::Unknown, end);
                };
                let declaration = event.declaration;
                let target = event.name;
                let arity = event.arguments.filter(|_| !event.optional);
                let finish = declaration.span.end;
                (
                    BindingOperation::Define {
                        name: target,
                        command: name,
                        span: declaration.span,
                        body: declaration.body,
                        conditional: !matches!(name, "def" | "gdef"),
                        global: matches!(name, "gdef" | "xdef"),
                        arity,
                    },
                    finish,
                )
            }
            _ if !name.is_empty() && source[end..].starts_with("{}") => {
                (BindingOperation::Read(name), end + 2)
            }
            _ => (BindingOperation::Unknown, end),
        }
    }
}

fn control_event(
    source: &str,
    start: usize,
    control: Option<(&str, usize)>,
    model: Option<ScopeView<'_>>,
) -> Result<(TokenKind, usize), FormatError> {
    let (name, end) = control.ok_or_else(|| {
        FormatError::Syntax(format!("incomplete control sequence at byte {start}"))
    })?;
    let constructed = model.and_then(|view| view.constructed.get(start).map(|(_, end)| *end));
    let environment = |begin| {
        if begin {
            TokenKind::BeginEnvironment
        } else {
            TokenKind::EndEnvironment
        }
    };
    if let Some(view) = model {
        if let Some(alias) = view.boundaries.get(start) {
            let finish = view
                .explicit_wrapper_ends
                .get(start)
                .copied()
                .or(constructed);
            return Ok((environment(alias.begin), finish.unwrap_or(end)));
        }
        if view.inline_math_shifts.contains_key(start) {
            return Ok((TokenKind::Math, end));
        }
    }
    if let Some((_, begin, finish)) = super::env_after_command(source, name, end) {
        return Ok((environment(begin), finish));
    }
    if let Some(finish) = super::primitive_data_end(source, name, end) {
        return Ok((TokenKind::Protected, finish));
    }
    let finish = super::let_declaration_end(source, name, end)
        .or(constructed)
        .or_else(|| super::literal_csname(source, start).map(|(_, finish)| finish))
        .or_else(|| super::test_operand_end(source, name, end))
        .or_else(|| super::definition_header_end(source, name, end))
        .unwrap_or(end);
    Ok((TokenKind::Command, finish))
}

fn structural_event(source: &str, start: usize, token: &SourceToken) -> (TokenKind, usize) {
    let end = token.span.end;
    match source.as_bytes()[start] {
        b'{' => (TokenKind::OpenBrace, start + 1),
        b'}' => (TokenKind::CloseBrace, start + 1),
        b'[' => (TokenKind::OpenBracket, start + 1),
        b']' => (TokenKind::CloseBracket, start + 1),
        b'%' => {
            let finish = if token.kind == SourceTokenKind::Comment {
                end
            } else {
                source[start..]
                    .find('\n')
                    .map_or(source.len(), |offset| start + offset)
            };
            (TokenKind::Comment, finish)
        }
        _ => {
            let bytes = &source.as_bytes()[start..end];
            let stop = if start == token.span.start || token.kind == SourceTokenKind::Text {
                memchr::memchr2(b'[', b']', bytes)
            } else {
                bytes
                    .iter()
                    .position(|byte| matches!(byte, b'\\' | b'%' | b'{' | b'}' | b'[' | b']'))
            };
            (TokenKind::Text, stop.map_or(end, |offset| start + offset))
        }
    }
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub fn visit_project_tokens(
    source: &str,
    config: &Config,
    compiled: &CompiledSyntax,
    ranges: &[Range<usize>],
    tokens: Option<&[SourceToken]>,
    inspect: impl FnMut(&SourceToken) -> bool,
    mut visit: impl FnMut(TokenKind, Range<usize>) -> bool,
) -> Result<bool, FormatError> {
    Segment::new(source, config, ranges, tokens).visit_checked(
        compiled,
        inspect,
        |kind, span, _| visit(kind, span),
    )
}

pub(super) fn read_segment(
    source: &str,
    config: &Config,
    compiled: &CompiledSyntax,
    inspect: impl FnOnce(&[Range<usize>], Option<&[SourceToken]>) -> bool,
) -> Result<bool, FormatError> {
    let mut reader = crate::source_model::ProjectReadIndex::default();
    let revision = crate::source::dependencies::SourceRevision::new(source);
    let batch = reader.read_literal(source, config, Some(compiled), None, revision)?;
    let tokens = (source.len() < crate::lexical_index::AppendLexicalIndex::WINDOW_BYTES)
        .then(|| batch.tokens());
    Ok(inspect(&batch.output.ranges, tokens.as_deref()))
}

pub(super) struct Segment<'a> {
    source: &'a str,
    config: &'a Config,
    ranges: &'a [Range<usize>],
    tokens: std::borrow::Cow<'a, [SourceToken]>,
    scopes: Option<crate::source_model::SegmentScopes>,
}

impl<'a> Segment<'a> {
    pub(super) fn new(
        source: &'a str,
        config: &'a Config,
        ranges: &'a [Range<usize>],
        tokens: Option<&'a [SourceToken]>,
    ) -> Self {
        let tokens = tokens.map_or_else(
            || std::borrow::Cow::Owned(LexicalIndex::new(source, ranges).into_tokens()),
            std::borrow::Cow::Borrowed,
        );
        let scopes = (source.contains('\\') || source.contains("^^"))
            .then(|| SourceModel::segment_scopes_from_tokens(source, config, ranges, &tokens));
        Self {
            source,
            config,
            ranges,
            tokens,
            scopes,
        }
    }

    pub(super) fn visit<'event>(
        &'event self,
        compiled: &CompiledSyntax,
        visit: impl FnMut(
            TokenKind,
            Range<usize>,
            Option<&'event crate::config::EnvironmentAlias>,
        ) -> bool,
    ) -> Result<bool, FormatError> {
        self.visit_checked(compiled, |_| true, visit)
    }

    fn visit_checked<'event>(
        &'event self,
        compiled: &CompiledSyntax,
        mut inspect: impl FnMut(&SourceToken) -> bool,
        mut visit: impl FnMut(
            TokenKind,
            Range<usize>,
            Option<&'event crate::config::EnvironmentAlias>,
        ) -> bool,
    ) -> Result<bool, FormatError> {
        let source = self.source;
        let config = self.config;
        let ranges = self.ranges;
        let tokens = self.tokens.as_ref();
        let model = self
            .scopes
            .as_ref()
            .map(crate::source_model::SegmentScopes::view);
        let opaque = model.map_or(&[][..], |scope| scope.opaque);
        let mut hidden = opaque.iter().peekable();
        let mut protected = ranges.iter().peekable();
        let matches = super::special_matches(source, config, compiled, false)?;
        let starts = super::special_match_starts(&matches);
        let mut stack = Vec::new();
        let mut delimiters = (!starts.is_empty()).then(super::LexMathState::default);
        let mut cursor = 0;
        let mut first = true;
        for token in tokens {
            if !inspect(token) {
                return Ok(false);
            }
            while cursor < token.span.end {
                let start = cursor;
                while hidden.next_if(|range| range.end <= start).is_some() {}
                while protected.next_if(|range| range.end <= start).is_some() {}
                let (kind, end) = if let Some(range) =
                    hidden.peek().filter(|range| range.start <= start)
                {
                    (TokenKind::Protected, range.end)
                } else if let Some(range) = protected.peek().filter(|range| range.start == start) {
                    (TokenKind::Protected, range.end)
                } else if let Some(state) = &mut delimiters
                    && let Some(event) = super::special_delimiter_at(
                        start,
                        state.brace_depth,
                        &config.syntax.special,
                        &matches,
                        &mut stack,
                    )
                {
                    event
                } else if source.as_bytes()[start] == b'\\' {
                    let control = token
                        .control(source)
                        .filter(|_| token.span.start == start)
                        .or_else(|| super::command_at(source, start));
                    if let Some(state) = &mut delimiters
                        && let Some(view) = model
                    {
                        state.control_token(source, start, control, model, view.constructed)?
                    } else {
                        control_event(source, start, control, model)?
                    }
                } else if let Some(state) = &mut delimiters {
                    let event = state.plain_token(
                        source,
                        start,
                        protected.peek().copied(),
                        &matches,
                        Some(&starts),
                    );
                    if !matches!(
                        event.0,
                        TokenKind::Space | TokenKind::Newline | TokenKind::Comment
                    ) {
                        state.pending_text_mode = false;
                    }
                    event
                } else {
                    structural_event(source, start, token)
                };
                cursor = end;
                let alias = if matches!(
                    kind,
                    TokenKind::BeginEnvironment | TokenKind::EndEnvironment
                ) {
                    model.and_then(|scope| scope.boundaries.get(start))
                } else {
                    None
                };
                if (first
                    || matches!(
                        kind,
                        TokenKind::OpenBrace
                            | TokenKind::CloseBrace
                            | TokenKind::OpenBracket
                            | TokenKind::CloseBracket
                            | TokenKind::Command
                            | TokenKind::BeginEnvironment
                            | TokenKind::EndEnvironment
                            | TokenKind::Comment
                    ))
                    && !visit(kind, start..end, alias)
                {
                    return Ok(false);
                }
                first = false;
            }
        }
        Ok(true)
    }
}
