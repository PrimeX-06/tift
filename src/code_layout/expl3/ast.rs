//! A source-indexed syntax tree. Executable subtrees share the same ranges as
//! their arguments; operands and literal text cannot install bindings.
use super::{
    Argument, ArgumentKind, Call, Range, Reader, Shapes, Strategy,
    cst::{Cst, Kind},
    document_header, expl3_semantics, hir,
    hir::{Binding, Meaning, Reason, Symbols, contents, operand},
    is_code_argument, is_expl3_name, parse_call, prefix_only, read_builtin, syntax, trivia,
};
use crate::source_model::SourceModel;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Definition,
    Alias,
    Variant,
    Declaration,
    Assignment,
    Conditional,
    Predicate,
    Loop,
    Map,
    Expansion,
    GroupBegin,
    GroupEnd,
    Primitive,
    Spacing,
    Call,
    Target,
    Callback,
    Operand,
    Literal,
    Prefix,
    Unknown,
    Error,
}

impl Role {
    fn of(name: &str, base: &str, signature: &str) -> Self {
        if expl3_semantics::definition_variant(name).is_some() {
            return Self::Definition;
        }
        match base {
            "cs_new_eq" | "cs_set_eq" | "cs_gset_eq" => Self::Alias,
            "cs_generate_variant" | "prg_generate_conditional_variant" => Self::Variant,
            "group_begin" => Self::GroupBegin,
            "group_end" => Self::GroupEnd,
            _ if prefix_only(name) => Self::Prefix,
            _ if signature.contains(['T', 'F']) => Self::Conditional,
            _ if base.ends_with("_p") => Self::Predicate,
            _ if base.contains("_map_") => Self::Map,
            _ if ["_while_", "_until_", "_step_", "_do_"]
                .iter()
                .any(|part| base.contains(part)) =>
            {
                Self::Loop
            }
            _ if base.starts_with("exp_") || base == "use" => Self::Expansion,
            _ if signature == "D" || base.starts_with("if_") => Self::Primitive,
            _ if base.ends_with("_new") || base.ends_with("_const") => Self::Declaration,
            _ if base.contains("_set") || base.contains("_gset") || base.ends_with("_clear") => {
                Self::Assignment
            }
            _ => Self::Call,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Node<'s> {
    pub role: Role,
    pub call: Option<Call<'s>>,
    pub meaning: Meaning,
    pub end: usize,
}

#[derive(Default)]
pub struct Program<'s> {
    pub nodes: BTreeMap<usize, Node<'s>>,
}

struct Parser<'s, 'a> {
    source: &'s str,
    cst: Cst,
    model: Option<&'a SourceModel>,
    forward: Shapes,
    symbols: Symbols,
    callback: Option<(&'s str, Range<usize>)>,
    outputs: BTreeMap<&'s str, Symbols>,
    guards: Vec<(&'s str, Symbols)>,
    imports: Vec<(usize, &'a crate::config::CommandImportEvent)>,
    executing: Vec<usize>,
    remaining: usize,
    docstrip: Option<bool>,
    program: Program<'s>,
}

impl<'s> Program<'s> {
    pub fn parse(
        source: &'s str,
        implicit: bool,
        protected: &[Range<usize>],
        context: Option<(&crate::Config, &SourceModel)>,
    ) -> Self {
        let mut imports = Vec::new();
        let loaders;
        if let Some((config, _)) = context
            && !config.syntax.command_import_events.is_empty()
        {
            loaders = SourceModel::loader_positions(source, None);
            imports.extend(SourceModel::command_imports(source, config, Some(&loaders)));
            imports.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
        }
        let cst = Cst::lex(source, implicit, protected);
        let mut parser = Parser {
            source,
            model: context.map(|(_, model)| model),
            forward: if source.contains(":w") || source.contains(":Np") {
                Shapes::from_tokens(source, &cst)
            } else {
                Shapes::default()
            },
            cst,
            symbols: Symbols::default(),
            callback: None,
            outputs: BTreeMap::new(),
            guards: Vec::new(),
            imports,
            executing: Vec::new(),
            remaining: source.len().saturating_add(65536),
            docstrip: None,
            program: Self::default(),
        };
        parser.walk(0..source.len(), 0, false);
        parser.program
    }
    pub fn call(&self, at: usize) -> Option<&Call<'s>> {
        self.nodes.get(&at)?.call.as_ref()
    }

    pub fn project(&self, span: &Range<usize>, map: impl Fn(usize) -> Option<usize>) -> Self {
        let project = |at: usize| map(at.checked_sub(span.start)?);
        let nodes = self
            .nodes
            .range(span.clone())
            .filter_map(|(&at, node)| {
                if node.end > span.end {
                    return None;
                }
                let at = project(at)?;
                let mut node = node.clone();
                node.end = project(node.end)?;
                if let Some(call) = &mut node.call {
                    call.end = node.end;
                    for argument in &mut call.arguments {
                        argument.range =
                            project(argument.range.start)?..project(argument.range.end)?;
                    }
                }
                Some((at, node))
            })
            .collect();
        Self { nodes }
    }
}

fn document_reader(args: &crate::config::EnvironmentArguments) -> Reader {
    Reader::Document(
        args.signature
            .clone()
            .unwrap_or_else(|| args.slots().map(char::from).collect()),
    )
}

impl<'s> Parser<'s, '_> {
    fn docstrip(&mut self, comment: &'s str) {
        let Some(guard) = comment
            .strip_prefix("%<")
            .and_then(|s| s.trim_end().strip_suffix('>'))
        else {
            return;
        };
        if let Some(name) = guard.strip_prefix('*') {
            let saved = self.symbols.clone();
            if let Some(output) = self.outputs.get(name) {
                self.symbols = output.clone();
            }
            self.guards.push((name, saved));
        } else if let Some(name) = guard.strip_prefix('/')
            && let Some((_, saved)) = self.guards.pop_if(|(opened, _)| *opened == name)
        {
            for output in name.split('|') {
                self.outputs.insert(output, self.symbols.clone());
            }
            self.symbols = saved;
        }
    }

    fn note(&mut self, span: Range<usize>, role: Role, reason: Option<Reason>) {
        self.program.nodes.insert(
            span.start,
            Node {
                role,
                end: span.end,
                call: None,
                meaning: Meaning {
                    issue: reason,
                    ..Default::default()
                },
            },
        );
    }

    fn mark(&mut self, span: Range<usize>, role: Role) {
        let mut i = self.cst.index(span.start);
        while let Some(t) = self.cst.tokens.get(i).filter(|t| t.range.start < span.end) {
            if t.control(self.source).is_some() {
                self.note(t.range.clone(), role, None);
            }
            i += 1;
        }
    }

    fn mark_heading(&mut self, span: Range<usize>) {
        self.mark(span.clone(), Role::Literal);
        // A displayed expl3 name can span several ordinary TeX tokens.
        for (&at, node) in self.program.nodes.range_mut(span.clone()) {
            if let Some((name, end)) = syntax::command_at(&self.source[..span.end], at)
                && is_expl3_name(name)
            {
                node.end = end;
            }
        }
    }

    fn imports(&mut self, start: usize) {
        while let Some((at, event)) = self.imports.pop_if(|(at, _)| *at <= start) {
            for (name, command) in &event.commands {
                let reader = command
                    .arguments
                    .as_ref()
                    .map_or(Reader::Unknown, document_reader);
                self.symbols
                    .bind(name.clone(), Binding::new(reader, at), command.global);
            }
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "The token walk tracks scope and deferred execution in source order."
    )]
    fn walk(&mut self, span: Range<usize>, depth: usize, deferred: bool) {
        if depth >= 48 {
            self.note(span, Role::Unknown, Some(Reason::Budget));
            return;
        }
        let source = self.source;
        let mut i = self.cst.index(span.start);
        let mut global = false;
        while let Some(token) = self.cst.tokens.get(i).filter(|t| t.range.start < span.end) {
            let range = token.range.clone();
            let active = token.expl3;
            let name = token.control(source);
            let kind = token.kind;
            i += 1;
            if !deferred && self.executing.is_empty() && !self.imports.is_empty() {
                self.imports(range.start);
            }
            match kind {
                Kind::Comment
                    if depth == 0
                        && source[range.clone()].starts_with("%<")
                        && *self
                            .docstrip
                            .get_or_insert_with(|| source.contains("\\begin{macrocode")) =>
                {
                    self.docstrip(&source[range]);
                    continue;
                }
                Kind::Open => {
                    self.symbols.enter();
                    continue;
                }
                Kind::Close => {
                    self.symbols.leave();
                    continue;
                }
                Kind::Error if active => {
                    self.note(range, Role::Error, Some(Reason::Malformed));
                    continue;
                }
                _ => {}
            }
            let Some(name) = name else { continue };
            let start = range.start;
            let end = range.end;
            match name {
                "global" => {
                    global = true;
                    continue;
                }
                "begingroup" | "group_begin:" => {
                    self.symbols.enter();
                    self.note(range, Role::GroupBegin, None);
                    continue;
                }
                "endgroup" | "group_end:" => {
                    self.symbols.leave();
                    self.note(range, Role::GroupEnd, None);
                    continue;
                }
                "ExplSyntaxOn" | "ExplSyntaxOff" => continue,
                _ => {}
            }
            let force_global = std::mem::take(&mut global);
            if !is_expl3_name(name) {
                if name == "begin"
                    && let Some(("function" | "variable" | "macro", true, header)) =
                        syntax::env_after_command(&source[..span.end], name, end)
                    && let Some(argument) = crate::layout::signature_argument_ranges(
                        source,
                        header..span.end,
                        "om".bytes(),
                    )
                    .last()
                    && source[argument.clone()].starts_with('{')
                {
                    self.mark_heading(argument.clone());
                    i = self.cst.index(argument.end);
                    continue;
                }
                if name == ":" {
                    let spacing =
                        source[..start].ends_with("\\:=") || source[end..].starts_with("=\\:");
                    self.note(
                        range,
                        if spacing {
                            Role::Spacing
                        } else {
                            Role::Operand
                        },
                        None,
                    );
                    continue;
                }
                if matches!(
                    name,
                    "Collect@Body" | "collect@body" | "string" | "noexpand" | "meaning"
                ) {
                    i = self.cst.skip(i);
                    if let Some(next) = self
                        .cst
                        .tokens
                        .get(i)
                        .filter(|t| t.range.end <= span.end && t.control(source).is_some())
                    {
                        self.note(
                            next.range.clone(),
                            if name.contains('@') {
                                Role::Callback
                            } else {
                                Role::Operand
                            },
                            None,
                        );
                        i += 1;
                    }
                    continue;
                }
                if let Some(next) =
                    self.traditional(range.clone(), name, depth, span.end, force_global)
                {
                    i = self.cst.index(next);
                    continue;
                }
                if !active
                    || self
                        .symbols
                        .get(name)
                        .is_none_or(|b| matches!(b.reader, Reader::Unknown))
                {
                    continue;
                }
            }
            let binding = self.symbols.get(name);
            let mut meaning = Meaning {
                binding: binding.map(|b| b.at),
                ..Default::default()
            };
            let mut read = if let Some(bound) = binding {
                if bound.conflict {
                    meaning.issue = Some(Reason::Conflict);
                }
                bound.reader.read(source, &self.cst, name, end, span.end)
            } else {
                read_builtin(&source[..span.end], name, end, Some(&self.cst))
            };
            if read.is_none()
                && binding.is_none()
                && let Some((_, sig)) = expl3_semantics::split_name(name)
                && !sig.contains(['w', 'p', 'D'])
                && let Some(mut candidate) = self.protected_call(name, end, span.end)
                && self.cst.covered_arguments(source, end, &candidate)
            {
                candidate.fixed_spelling = true;
                read = Some(candidate);
            }
            if read.is_none() && binding.is_none() && name.contains('w') {
                if let Some(slots) = self
                    .model
                    .and_then(|m| m.invocation_argument_ranges_at(start))
                    && let Some(last) = slots.last().filter(|s| s.range.end <= span.end)
                {
                    let (base, signature) = expl3_semantics::split_name(name).unwrap_or((name, ""));
                    read = Some(Call {
                        name,
                        base,
                        signature,
                        end: last.range.end,
                        fixed_spelling: true,
                        arguments: slots
                            .iter()
                            .map(|s| Argument {
                                range: s.range.clone(),
                                kind: ArgumentKind::Delimited,
                                strategy: Strategy::Document(s.slot),
                            })
                            .collect(),
                    });
                } else if deferred
                    && let Some((at, reader)) = self.forward.get(name)
                    && *at > start
                {
                    meaning.binding = Some(*at);
                    read = reader.read(source, &self.cst, name, end, span.end);
                }
            }
            if read.is_none()
                && let Some((call, origin, projections)) =
                    self.callback_projection_call(name, end, span.end)
            {
                meaning.inputs.push(origin);
                meaning.projections = projections;
                read = Some(call);
            }
            let Some(mut call) = read else {
                if deferred
                    && let Some(reader) = binding.map(|b| &b.reader).or_else(|| {
                        self.forward
                            .get(name)
                            .filter(|(at, _)| *at > start)
                            .map(|(_, r)| r)
                    })
                    && let Some(next) = reader.dynamic_end(source, &self.cst, end, span.end)
                {
                    meaning.issue = Some(Reason::Dynamic);
                    meaning.inputs.push(end..next);
                    self.program.nodes.insert(
                        start,
                        Node {
                            role: Role::Prefix,
                            call: None,
                            meaning,
                            end: next,
                        },
                    );
                    self.mark(end..next, Role::Operand);
                    i = self.cst.index(next);
                    continue;
                }
                if deferred
                    && let Some((base, signature)) = expl3_semantics::split_name(name)
                    && let Some(head) = signature
                        .strip_suffix("TF")
                        .or_else(|| signature.strip_suffix(['T', 'F']))
                    && let Some(prefix) =
                        parse_call(&source[..span.end], &format!("{base}:{head}"), end)
                    && trivia::skip_until(source, prefix.end, span.end) == span.end
                {
                    meaning.issue = Some(Reason::Caller);
                    meaning.inputs = prefix
                        .arguments
                        .iter()
                        .map(|arg| arg.range.clone())
                        .collect();
                    self.program.nodes.insert(
                        start,
                        Node {
                            role: Role::Prefix,
                            call: None,
                            meaning,
                            end: prefix.end,
                        },
                    );
                    self.mark(end..prefix.end, Role::Operand);
                    i = self.cst.index(prefix.end);
                    continue;
                }
                let prefix = source[..start]
                    .trim_end()
                    .strip_suffix('{')
                    .map(str::trim_end);
                if prefix.is_some_and(|s| s.ends_with('='))
                    && source[end..].trim_start().starts_with('}')
                {
                    self.note(range, Role::Callback, None);
                    continue;
                }
                let issue = meaning.issue.unwrap_or_else(|| {
                    if let Some((map, origin)) = &self.callback
                        && source[end..span.end].trim_start().starts_with('#')
                    {
                        meaning.inputs.push(origin.clone());
                        let at = trivia::skip_until(source, end, span.end);
                        if *map == "prop_map_inline"
                            && matches!(name, "use_i:nn" | "use_ii:nn")
                            && source[at..span.end].trim_end() == "#2"
                        {
                            meaning.projections = (0..2)
                                .map(|index| hir::Projection {
                                    parameter: at..at + 2,
                                    index,
                                })
                                .collect();
                        }
                        return Reason::CallbackInput;
                    }
                    if deferred && source[end..span.end].trim().is_empty() {
                        Reason::Caller
                    } else if name.contains(":w") {
                        Reason::UnknownDelimiter
                    } else {
                        Reason::MissingArgument
                    }
                });
                let next = self.recover(i, span.end);
                meaning.issue = Some(issue);
                self.program.nodes.insert(
                    start,
                    Node {
                        role: Role::Unknown,
                        end: next,
                        call: None,
                        meaning,
                    },
                );
                self.mark(end..next, Role::Literal);
                i = self.cst.index(next);
                continue;
            };
            let role = Role::of(name, call.base, call.signature);
            meaning.resolve(source, &call, &self.symbols, &self.cst);
            self.expansion(&mut call, &mut meaning, span.end);
            if let Some(bound) = binding {
                if !deferred && let Some(body) = bound.body.clone() {
                    self.execute_body(body, depth, &mut meaning);
                }
            } else {
                self.install(&call, role, start, force_global);
            }
            meaning.cases = self.children(&call, role, depth, deferred, span.end);
            i = self.cst.index(call.end);
            self.program.nodes.insert(
                start,
                Node {
                    role,
                    end: call.end,
                    call: Some(call),
                    meaning,
                },
            );
        }
    }

    fn callback_projection_call(
        &self,
        name: &'s str,
        command_end: usize,
        limit: usize,
    ) -> Option<(Call<'s>, Range<usize>, Vec<hir::Projection>)> {
        let (map, origin) = self.callback.as_ref()?;
        if *map != "prop_map_inline" || !matches!(name, "use_i:nn" | "use_ii:nn") {
            return None;
        }

        let parameter_start = self.cst.argument_start(command_end, limit)?;
        let parameter_end = parameter_start.checked_add(2)?;
        if self.source.get(parameter_start..parameter_end)? != "#2"
            || !self.source[parameter_end..limit].trim().is_empty()
        {
            return None;
        }
        let token = self.cst.tokens.get(self.cst.index(parameter_start))?;
        if token.kind != Kind::Parameter || token.range.start != parameter_start {
            return None;
        }

        let (base, signature) = expl3_semantics::split_name(name)?;
        let range = parameter_start..parameter_end;
        let arguments = (0..2)
            .map(|_| Argument {
                kind: ArgumentKind::Projected,
                strategy: Strategy::Literal,
                range: range.clone(),
            })
            .collect();
        let projections = (0..2)
            .map(|index| hir::Projection {
                parameter: range.clone(),
                index,
            })
            .collect();
        Some((
            Call {
                name,
                base,
                signature,
                arguments,
                end: parameter_end,
                fixed_spelling: false,
            },
            origin.clone(),
            projections,
        ))
    }

    // A literal declaration inside a replacement takes effect on invocation.
    // Keep its original syntax tree: a second invocation may have new bindings.
    fn execute_body(&mut self, body: Range<usize>, depth: usize, meaning: &mut Meaning) {
        let Some(left) = self.remaining.checked_sub(body.len() + 1) else {
            meaning.issue = Some(Reason::Budget);
            return;
        };
        self.remaining = left;
        if !self.source[body.clone()].contains('\\') {
            return;
        }
        if self.executing.contains(&body.start) {
            meaning.issue = Some(Reason::Cycle);
            return;
        }
        if self.executing.len() >= 12 || depth >= 47 {
            meaning.issue = Some(Reason::Budget);
            return;
        }
        self.executing.push(body.start);
        let syntax = std::mem::take(&mut self.program);
        self.walk(body, depth + 1, false);
        self.program = syntax;
        self.executing.pop();
    }

    fn protected_call(&self, name: &'s str, end: usize, limit: usize) -> Option<Call<'s>> {
        let text = &self.source[..limit];
        let mut call = parse_call(text, name, end)?;
        if call.base == "exp_args" {
            let first = call.arguments.first()?;
            let callee = text[first.range.clone()].strip_prefix('\\')?;
            if self.symbols.get(callee).is_none()
                && let Some(actual) = parse_call(text, callee, first.range.end)
                && actual.end > call.end
            {
                call.arguments
                    .extend(actual.arguments.into_iter().skip(call.arguments.len() - 1));
                call.end = actual.end;
            }
        }
        Some(call)
    }

    fn recover(&self, mut i: usize, limit: usize) -> usize {
        while let Some(t) = self.cst.tokens.get(i).filter(|t| t.range.start < limit) {
            if matches!(
                t.control(self.source),
                Some("ExplSyntaxOff" | "ExplSyntaxOn" | "group_end:" | "endgroup")
            ) || matches!(t.kind, Kind::Close | Kind::Error | Kind::Verbatim)
            {
                return t.range.start;
            }
            i = self.cst.after_group(i).unwrap_or(i + 1);
        }
        limit
    }

    fn traditional(
        &mut self,
        range: Range<usize>,
        name: &str,
        depth: usize,
        limit: usize,
        global: bool,
    ) -> Option<usize> {
        let source = &self.source[..limit];
        let end = range.end;
        if let Some((target, value, finish, _)) = syntax::command_copy(source, name, end) {
            let b = self
                .symbols
                .get(value)
                .cloned()
                .unwrap_or_else(|| Binding::new(Reader::named(value), range.start));
            self.symbols.bind(target.into(), b, global);
            self.note(range.start..finish, Role::Alias, None);
            self.mark(end..finish, Role::Operand);
            return Some(finish);
        }
        if name == "let" {
            let start = trivia::skip(source, end);
            let (target, finish) = syntax::command_at(source, start)?;
            let at = trivia::skip(source, finish);
            let at = trivia::skip(source, at + usize::from(source[at..].starts_with('=')));
            let (value, after) = syntax::command_at(source, at)?;
            let b = self
                .symbols
                .get(value)
                .cloned()
                .unwrap_or_else(|| Binding::new(Reader::named(value), range.start));
            self.symbols.bind(target.into(), b, global);
            self.note(range.start..after, Role::Alias, None);
            self.note(start..finish, Role::Target, None);
            self.note(at..after, Role::Operand, None);
            return Some(after);
        }
        let (target, reader, body, finish) = if let Some((target, spec, header)) =
            document_header(source, name, end)
        {
            let open = trivia::skip(source, header);
            let finish = syntax::balanced_end(source, open, b'{', b'}')?;
            (
                target.into(),
                Reader::Document(spec.replace('~', " ")),
                open + 1..finish - 1,
                finish,
            )
        } else if matches!(name, "def" | "gdef" | "edef" | "xdef") {
            let (target, finish) = syntax::command_at(source, trivia::skip(source, end))?;
            let open = syntax::parameter_text_end(source, finish)?;
            let after = syntax::balanced_end(source, open, b'{', b'}')?;
            (
                target.into(),
                Reader::parameters(source, &self.cst, finish..open),
                open + 1..after - 1,
                after,
            )
        } else {
            let declaration = syntax::source_command_declaration(source, range.start, name, end)?;
            let reader = declaration
                .signature
                .as_ref()
                .map_or(Reader::Unknown, document_reader);
            (
                declaration.name,
                reader,
                declaration.body,
                declaration.span.end,
            )
        };
        let mut binding = Binding::new(reader, range.start);
        binding.body = Some(body.clone());
        self.symbols
            .bind(target, binding, global || matches!(name, "gdef" | "xdef"));
        self.note(range.start..finish, Role::Definition, None);
        self.mark(end..body.start, Role::Target);
        let old = self.symbols.clone();
        self.walk(body, depth + 1, true);
        self.symbols = old;
        Some(finish)
    }

    fn expansion(&self, call: &mut Call<'s>, meaning: &mut Meaning, limit: usize) {
        let Some(target) = meaning.target.as_deref() else {
            return;
        };
        if meaning.issue.is_some() {
            return;
        }
        if call.name != "use:c" && call.base != "exp_args" && call.name != "exp_after:wN" {
            if let Some((_, signature)) = expl3_semantics::split_name(target)
                && self.symbols.get(target).is_none()
                && let Some(suffix) = signature.get(meaning.inputs.len()..)
                && matches!(suffix, "T" | "F" | "TF")
                && call.signature.ends_with(suffix)
                && let Some(tail) = read_builtin(
                    &self.source[..limit],
                    &format!("branch:{suffix}"),
                    call.end,
                    Some(&self.cst),
                )
            {
                call.end = tail.end;
                meaning
                    .inputs
                    .extend(tail.arguments.iter().map(|a| a.range.clone()));
                call.arguments.extend(tail.arguments);
            }
            return;
        }
        let reader = self
            .symbols
            .get(target)
            .map_or_else(|| Reader::named(target), |b| b.reader.clone());
        let after = call.name == "exp_after:wN";
        let Some(mut actual) = reader.read(
            self.source,
            &self.cst,
            target,
            call.arguments
                .get(usize::from(after))
                .map_or(call.end, |a| a.range.end),
            limit,
        ) else {
            return;
        };
        if actual.end >= call.end {
            call.fixed_spelling |= actual.fixed_spelling;
            for (slot, arg) in actual.arguments.iter_mut().enumerate() {
                if arg.kind != ArgumentKind::Branch
                    && expl3_semantics::is_code_argument(
                        actual.base,
                        actual.signature,
                        slot,
                        actual.signature.len(),
                    )
                {
                    arg.kind = ArgumentKind::Code;
                }
                if call.base == "exp_args"
                    && let Some(input) = call.arguments.get(slot + 1)
                    && input.strategy != Strategy::Literal
                    && arg.kind != ArgumentKind::Branch
                {
                    arg.strategy = input.strategy;
                }
            }
            meaning.inputs = actual.arguments.iter().map(|a| a.range.clone()).collect();
            call.arguments.truncate(if after { 2 } else { 1 });
            call.arguments.extend(actual.arguments);
            call.end = actual.end;
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Declaration forms update the same scoped definition state."
    )]
    fn install(&mut self, call: &Call, role: Role, at: usize, global: bool) {
        if !matches!(
            role,
            Role::Alias | Role::Definition | Role::Variant | Role::Declaration | Role::Assignment
        ) {
            return;
        }
        let source = self.source;
        let Some(raw) = operand(source, call, 0) else {
            return;
        };
        let target = if call.signature.starts_with('c') {
            let Ok(name) = self.symbols.expand(raw) else {
                return;
            };
            name
        } else {
            let Some(name) = raw.strip_prefix('\\') else {
                return;
            };
            name.into()
        };
        let global = global
            || call.base.contains("_gset")
            || call.base.contains("_new")
            || call.base.ends_with("_const")
            || role == Role::Variant;
        let mut binding = Binding::new(Reader::Unknown, at);
        match role {
            Role::Alias => {
                if let Some(value) = operand(source, call, 1) {
                    let expanded;
                    let value = if call.signature.ends_with('c') {
                        let Ok(name) = self.symbols.expand(value) else {
                            self.symbols.bind(target, binding, global);
                            return;
                        };
                        expanded = name;
                        expanded.as_str()
                    } else {
                        value.trim_start_matches('\\')
                    };
                    binding = self.symbols.get(value).cloned().unwrap_or_else(|| {
                        let reader = if matches!(
                            value,
                            "chapter"
                                | "section"
                                | "subsection"
                                | "subsubsection"
                                | "paragraph"
                                | "subparagraph"
                                | "part"
                        ) {
                            Reader::Section
                        } else {
                            Reader::named(value)
                        };
                        Binding::new(reader, at)
                    });
                }
            }
            Role::Definition => {
                binding.reader = if call.signature.contains('p') {
                    Reader::parameters(source, &self.cst, call.arguments[1].range.clone())
                } else {
                    Reader::named(&target)
                };
                binding.body = call.arguments.last().map(|a| contents(source, &a.range));
                if call.base.starts_with("prg_")
                    && let Some((base, sig)) = expl3_semantics::split_name(&target)
                    && let Some(forms) = operand(source, call, call.arguments.len() - 2)
                {
                    for form in forms.split(',').map(str::trim) {
                        let mut branch = binding.clone();
                        let name = match form {
                            "p" => format!("{base}_p:{sig}"),
                            "T" | "F" | "TF" => {
                                branch.reader = binding.reader.branches(form);
                                format!("{target}{form}")
                            }
                            _ => continue,
                        };
                        self.symbols.bind(name, branch, global);
                    }
                    return;
                }
            }
            Role::Variant => {
                let Some((base, signature)) = expl3_semantics::split_name(&target) else {
                    return;
                };
                let Some(spec) = operand(source, call, 1) else {
                    return;
                };
                for variant in spec.split(',').map(str::trim) {
                    if !variant.is_ascii() || variant.len() > signature.len() {
                        continue;
                    }
                    let name = format!("{base}:{variant}{}", &signature[variant.len()..]);
                    if !is_expl3_name(&name) {
                        continue;
                    }
                    let forms = operand(source, call, 2).unwrap_or("");
                    for form in forms.split(',').map(str::trim) {
                        let (original, derived) = match form {
                            "" => (target.clone(), name.clone()),
                            "p" => (
                                format!("{base}_p:{signature}"),
                                name.replacen(':', "_p:", 1),
                            ),
                            "T" | "F" | "TF" => {
                                (format!("{target}{form}"), format!("{name}{form}"))
                            }
                            _ => continue,
                        };
                        let mut b = self
                            .symbols
                            .get(&original)
                            .cloned()
                            .unwrap_or_else(|| Binding::new(Reader::named(&derived), at));
                        if matches!(b.reader, Reader::Builtin(_)) {
                            b.reader = Reader::named(&derived);
                        }
                        b.at = at;
                        self.symbols.bind(derived, b, true);
                    }
                }
                return;
            }
            _ => {
                if matches!(
                    call.base,
                    "tl_set"
                        | "tl_gset"
                        | "tl_const"
                        | "str_set"
                        | "str_gset"
                        | "str_const"
                        | "int_set"
                        | "int_gset"
                ) && let Some(value) = operand(source, call, 1)
                {
                    binding.value = if call.signature.ends_with(['e', 'x', 'V', 'o', 'f']) {
                        self.symbols.expand(value).ok()
                    } else {
                        Some(value.to_owned())
                    };
                }
            }
        }
        self.symbols.bind(target, binding, global);
    }

    fn case_arms(&self, span: Range<usize>) -> Option<Vec<hir::CaseArm>> {
        let mut arms = Vec::new();
        let mut cursor = span.start;
        while self.cst.argument_start(cursor, span.end)? < span.end {
            let mut group = || {
                let start = self.cst.argument_start(cursor, span.end)?;
                let end = syntax::balanced_end(&self.source[..span.end], start, b'{', b'}')?;
                cursor = end;
                Some(start..end)
            };
            arms.push(hir::CaseArm {
                test: group()?,
                body: group()?,
            });
        }
        Some(arms)
    }

    fn callback_slot(&self, call: &Call, slot: usize, deferred: bool) -> bool {
        let arg = &call.arguments[slot];
        let index = match arg.strategy {
            Strategy::Document(index) => index,
            _ if arg.kind == ArgumentKind::Token => slot,
            _ => return false,
        };
        let definition = match self.symbols.get(call.name) {
            Some(b) => b.body.clone(),
            None if deferred => self.forward.get(call.name).and_then(|(at, reader)| {
                if *at < call.end || *reader == Reader::Unknown {
                    return None;
                }
                let (name, end) = syntax::command_at(self.source, *at)?;
                expl3_semantics::definition_body(self.source, name, end)
            }),
            None => None,
        };
        let Some(body) = definition else { return false };
        let source = self.source;
        let parameter = format!("#{}", index + 1);
        source[body.clone()]
            .match_indices(&parameter)
            .any(|(at, _)| {
                let start = body.start + at;
                let i = self.cst.index(start);
                let token = &self.cst.tokens[i];
                if token.kind != Kind::Parameter || source[..start].ends_with('#') {
                    return false;
                }
                // A parameter consumed by another command (e.g. the register
                // in a setter) does not invoke the supplied control sequence.
                if self
                    .program
                    .nodes
                    .range(body.start..start)
                    .rev()
                    .find_map(|(_, node)| node.call.as_ref())
                    .is_some_and(|outer| outer.arguments.iter().any(|arg| arg.range.start == start))
                {
                    return false;
                }
                // A forward definition may not have an AST yet.
                if self.cst.tokens[..i]
                    .iter()
                    .rev()
                    .find(|t| !t.trivia())
                    .and_then(|t| t.control(source))
                    .and_then(expl3_semantics::split_name)
                    .is_some_and(|(_, signature)| signature.starts_with(['N', 'V']))
                {
                    return false;
                }
                let next = trivia::skip_until(source, start + parameter.len(), body.end);
                let tail = &source[next..body.end];
                if tail.starts_with('{') {
                    return true;
                }
                tail.starts_with('#')
                    && tail.as_bytes().get(1).is_some_and(u8::is_ascii_digit)
                    && source[trivia::skip_until(source, next + 2, body.end)..body.end]
                        .starts_with('{')
            })
    }

    // A leading exp_not:n in use:e returns its contents as code. Keep the
    // syntax inside its braces even when a final argument comes from outside.
    fn delayed_code(&mut self, span: Range<usize>, depth: usize) {
        let source = self.source;
        let start = trivia::skip_until(source, span.start, span.end);
        let Some(quote) = self.program.call(start).filter(|c| {
            c.name == "exp_not:n" && c.arguments.len() == 1 && self.symbols.get(c.name).is_none()
        }) else {
            return;
        };
        let next = trivia::skip_until(source, quote.end, span.end);
        let body = contents(source, &quote.arguments[0].range);
        let saved = self.symbols.clone();
        self.walk(body.clone(), depth, true);
        self.symbols = saved;
        let Some(end) = syntax::balanced_end(&source[..span.end], next, b'{', b'}') else {
            return;
        };
        let Some((&at, node)) = self
            .program
            .nodes
            .range_mut(body.clone())
            .rev()
            .find(|(_, n)| n.end == body.end && n.meaning.issue == Some(Reason::MissingArgument))
        else {
            return;
        };
        let Some((name, after)) = syntax::command_at(source, at) else {
            return;
        };
        if self.symbols.get(name).is_none()
            && let Some(head) = name.strip_suffix('n')
            && let Some(prefix) = read_builtin(&source[..body.end], head, after, Some(&self.cst))
            && trivia::skip_until(source, prefix.end, body.end) == body.end
        {
            node.role = Role::Prefix;
            node.end = prefix.end;
            node.meaning.inputs = prefix.arguments.into_iter().map(|a| a.range).collect();
            node.meaning.inputs.push(next..end);
            node.meaning.issue = Some(Reason::Dynamic);
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Child argument selection follows the role dispatch for a single call."
    )]
    fn children(
        &mut self,
        call: &Call<'s>,
        role: Role,
        depth: usize,
        deferred: bool,
        limit: usize,
    ) -> Vec<hir::CaseArm> {
        let source = self.source;
        let mut arms = Vec::new();
        let mut cases = Vec::new();
        for (slot, arg) in call.arguments.iter().enumerate() {
            let body = contents(source, &arg.range);
            if let Strategy::Branch(test) = arg.strategy {
                arms.push((test, body));
                continue;
            }
            if matches!(
                (call.base, slot),
                ("bool_case" | "bool_case_true", 0)
                    | (
                        "str_case" | "str_case_e" | "int_case" | "tl_case" | "dim_case",
                        1
                    )
            ) && let Some(pairs) = self.case_arms(body.clone())
            {
                let before = self.symbols.clone();
                let mut joined = before.clone();
                for pair in &pairs {
                    self.symbols = before.clone();
                    self.walk(contents(source, &pair.test), depth + 1, deferred);
                    self.symbols = before.clone();
                    self.walk(contents(source, &pair.body), depth + 1, deferred);
                    joined.join(&self.symbols, call.end);
                }
                self.symbols = joined;
                cases = pairs;
                continue;
            }
            let code = arg.kind == ArgumentKind::Code
                || (is_code_argument(call, slot) && arg.kind != ArgumentKind::Token);
            let document_group = matches!(arg.strategy, Strategy::Document(_))
                && source[arg.range.clone()].starts_with(['{', '[']);
            let message = matches!(call.base, "msg_new" | "msg_set") && slot >= 2;
            let nested = (document_group
                || (arg.kind == ArgumentKind::General && body != arg.range))
                && source[body.clone()].contains('\\')
                && (role != Role::Declaration || arg.strategy == Strategy::Construct || message)
                && (!call.base.starts_with("msg_") || message)
                && !matches!(call.base, "exp_not" | "tl_to_str" | "token_to_str");
            if code || nested {
                let old = self.symbols.clone();
                let outer = self.callback.clone();
                if role == Role::Map && code {
                    self.callback = call
                        .arguments
                        .first()
                        .map(|arg| (call.base, arg.range.clone()));
                }
                self.walk(
                    body.clone(),
                    depth + 1,
                    deferred || message || matches!(role, Role::Definition | Role::Assignment),
                );
                if matches!(call.name, "use:e" | "use:x") && self.symbols.get(call.name).is_none() {
                    self.delayed_code(body, depth + 2);
                }
                self.callback = outer;
                if matches!(role, Role::Map | Role::Loop) && code {
                    self.symbols.join(&old, arg.range.start);
                } else if !matches!(call.name, "use:n" | "use:e" | "use:x") {
                    self.symbols = old;
                }
            } else {
                if self.callback_slot(call, slot, deferred) {
                    self.mark(body, Role::Callback);
                    continue;
                }
                let child = match (role, slot, arg.kind) {
                    (Role::Definition | Role::Alias | Role::Declaration, 0, _) => Role::Target,
                    (Role::Expansion, _, _) if call.base == "exp_not" => Role::Operand,
                    (Role::Loop, _, ArgumentKind::Token)
                        if call.base.ends_with("_function") && slot + 1 == call.arguments.len() =>
                    {
                        Role::Callback
                    }
                    (Role::Expansion, 1, _)
                        if call.base == "exp_args"
                            && operand(source, call, 0).is_some_and(|s| {
                                expl3_semantics::definition_variant(s.trim_start_matches('\\'))
                                    .is_some()
                            }) =>
                    {
                        Role::Target
                    }
                    (Role::Map | Role::Variant | Role::Expansion, _, ArgumentKind::Token)
                        if slot + 1 == call.arguments.len() || role != Role::Map =>
                    {
                        Role::Callback
                    }
                    (_, _, ArgumentKind::Token | ArgumentKind::Value) => Role::Operand,
                    _ => Role::Literal,
                };
                self.mark(body, child);
            }
        }
        if arms.is_empty() {
            return cases;
        }
        let known = match call.base {
            "str_if_eq" | "tl_if_eq" if call.signature.starts_with("nn") => {
                let a = operand(source, call, 0).unwrap_or_default();
                let b = operand(source, call, 1).unwrap_or_default();
                (!a.contains(['#', '\\']) && !b.contains(['#', '\\'])).then_some(a == b)
            }
            "bool_if" => match operand(source, call, 0) {
                Some("\\c_true_bool") => Some(true),
                Some("\\c_false_bool") => Some(false),
                _ => None,
            },
            _ => None,
        };
        let before = self.symbols.clone();
        let mut after: Option<Symbols> = None;
        let single = arms.len() == 1;
        for (test, body) in arms {
            self.symbols = before.clone();
            let first = trivia::skip(source, body.start);
            if let Some((name, end)) = syntax::command_at(source, first)
                && is_expl3_name(name)
                && trivia::skip(source, end) == body.end
                && parse_call(&source[..body.end], name, end).is_none()
                && let Some(actual) = parse_call(&source[..limit], name, call.end)
                && actual.end > call.end
            {
                self.note(first..end, Role::Callback, None);
                self.program.nodes.get_mut(&first).unwrap().meaning.inputs =
                    actual.arguments.into_iter().map(|a| a.range).collect();
            } else {
                self.walk(body, depth + 1, deferred);
            }
            if known.is_some_and(|v| v != test) {
                continue;
            }
            if let Some(ref mut joined) = after {
                joined.join(&self.symbols, call.end);
            } else {
                after = Some(self.symbols.clone());
            }
        }
        self.symbols = after.unwrap_or_else(|| before.clone());
        if single && known.is_none() {
            self.symbols.join(&before, call.end);
        }
        cases
    }
}
