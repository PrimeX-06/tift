//! A lazy, source-ordered LaTeX tree over the same readers used by layout.
use super::{
    EnvironmentArguments, InvocationRule, Resolution, RuleMeaning, RuleOrigin, SourceModel, syntax,
};
use crate::syntax::{
    BlockKind,
    xparse::{ArgumentReader, ArgumentSlot, Signature},
};
use crate::tex_cst::{Cst, Kind};
use std::{borrow::Cow, cmp::Reverse, ops::Range, rc::Rc};

/// The proven use of an argument by a command or a forwarding wrapper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArgumentRole {
    /// An operand whose interpretation depends on the caller.
    Inherited,
    /// A text operand.
    Text,
    /// A mathematical expression.
    Math,
    /// Data that must not be interpreted as executable code here.
    Literal,
    /// Stored for later execution, or discarded by a definition.
    Stored,
    /// A file name or path.
    Path,
    /// An option list.
    Keys,
}

/// Typed syntax layered over the lossless leaves. Declaration indices refer to
/// the corresponding declaration slice of the same source model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeKind {
    /// Root of the document snapshot.
    Document,
    /// Source preceding the document body.
    Preamble,
    /// Source outside the active document range.
    Inactive,
    /// Command definition indexed in the model's declarations.
    Definition(usize),
    /// Environment definition indexed in the model's declarations.
    EnvironmentDefinition(usize),
    /// Replacement text stored by a definition.
    Replacement,
    /// Control sequence binding such as `\let`.
    Binding,
    /// Structural block classified by its delimiters.
    Structure(BlockKind),
    /// Indexed branch of a structural block.
    Branch(usize),
    /// Invocation of a control sequence.
    Call,
    /// Operand of a command or environment.
    Argument {
        /// Position in the argument signature.
        slot: usize,
        /// Interpretation established by the reader.
        role: ArgumentRole,
    },
    /// Group delimited by TeX grouping characters.
    Group,
    /// Comment preserved in the source tree.
    Comment,
    /// Opaque content retained verbatim.
    Literal,
    /// Malformed region recorded during parsing.
    Error,
}

/// Half-open source intervals. The parent always precedes the child in the arena.
#[derive(Clone, Debug)]
pub struct LatexNode {
    /// Kind of syntax found here.
    pub kind: NodeKind,
    /// Full spelling, including delimiters.
    pub span: Range<usize>,
    /// Operand contents, block interior, or control sequence for a call.
    pub body: Range<usize>,
    /// Index of the smallest enclosing structural node.
    pub parent: Option<usize>,
    /// Confidence in this node's boundaries.
    pub resolution: Resolution,
}

/// Immutable syntax and exact TeX spellings for one document snapshot.
#[derive(Debug)]
pub struct LatexTree {
    /// One ordered partition of every byte in the original file.
    pub cst: Cst,
    nodes: Vec<LatexNode>,
    // Direct-child links keep tree traversal linear even for deeply nested
    // source spans.
    first_child: Vec<usize>,
    next_sibling: Vec<usize>,
}

impl SourceModel {
    /// Materializes the typed tree once per immutable snapshot.
    #[must_use]
    pub fn latex_tree(&self) -> &LatexTree {
        self.tree.get_or_init(|| Rc::new(LatexTree::build(self)))
    }

    /// Returns the rules in effect at recorded call sites, in source order.
    #[must_use]
    pub fn invocations(&self) -> &[InvocationRule] {
        &self.semantic.invocations
    }

    /// Extent of the root document before any trailing examples or package code.
    /// When no root terminator is proven, retain the complete source.
    #[must_use]
    pub fn active_range(&self) -> Range<usize> {
        let end = self
            .structure
            .as_ref()
            .and_then(|(_, blocks)| {
                blocks.iter().find(|block| {
                    block.kind == BlockKind::Environment
                        && block.name == "document"
                        && block.parent.is_none()
                        && !block.end.is_empty()
                })
            })
            .map_or_else(|| self.source().len(), |block| block.end.end);
        0..end
    }

    /// Declarations before the verified document terminator, in source order.
    #[must_use]
    pub fn active_declarations(&self) -> &[super::Declaration] {
        let end = self.active_range().end;
        let declarations = self.declarations();
        &declarations[..declarations.partition_point(|d| d.span.start < end)]
    }
}

/// Read the same signature grammar as the structural and domain readers.
/// Keep absent optionals absent, and keep empty operands present.
pub(super) fn read_arguments(
    reader: &mut ArgumentReader<'_>,
    cursor: usize,
    args: &EnvironmentArguments,
) -> Option<(usize, Vec<ArgumentSlot>)> {
    let shape = match &args.signature {
        Some(shape) => shape.as_str(),
        None if args.arguments <= 9 => {
            let first = usize::from(!args.optional_arguments);
            &"ommmmmmmmm"[first..=args.arguments]
        }
        None => return None,
    };
    scan(reader, cursor, shape)
}

fn scan(
    reader: &mut ArgumentReader<'_>,
    cursor: usize,
    shape: &str,
) -> Option<(usize, Vec<ArgumentSlot>)> {
    let source = reader.source;
    if !syntax::xparse::extended(shape) && shape.contains(['p', 'd', 'O', 'l']) {
        let mut end = cursor;
        let mut slots = Vec::new();
        for (slot, kind) in shape.bytes().enumerate() {
            if let Some(range) =
                crate::layout::environment_argument_range(source, end, source.len(), kind)
            {
                end = range.end;
                let body = if matches!(kind, b'o' | b'O' | b'p' | b'd')
                    || source.as_bytes()[range.start] == b'{'
                {
                    range.start + 1..range.end - 1
                } else {
                    range.clone()
                };
                slots.push(ArgumentSlot { range, body, slot });
            } else if kind == b'm' {
                return None;
            }
        }
        return Some((end, slots));
    }
    reader.read(&Signature::parse(shape)?, cursor)
}

impl LatexTree {
    /// Nodes in preorder, including recovery regions and unbound commands.
    #[must_use]
    pub fn nodes(&self) -> &[LatexNode] {
        &self.nodes
    }

    /// All nodes starting at this original byte, outermost first.
    pub fn at(&self, offset: usize) -> impl Iterator<Item = &LatexNode> {
        let start = self.nodes.partition_point(|n| n.span.start < offset);
        self.nodes[start..]
            .iter()
            .take_while(move |n| n.span.start == offset)
    }

    /// Iterate direct children of the node at an arena index.
    pub fn children(&self, index: usize) -> impl Iterator<Item = &LatexNode> {
        let mut child = self.first_child.get(index).copied().unwrap_or(usize::MAX);
        std::iter::from_fn(move || {
            if child == usize::MAX {
                return None;
            }
            let node = self.nodes.get(child)?;
            child = self.next_sibling[child];
            Some(node)
        })
    }

    fn add(
        &mut self,
        kind: NodeKind,
        span: Range<usize>,
        body: Range<usize>,
        resolution: Resolution,
    ) {
        self.nodes.push(LatexNode {
            kind,
            span,
            body,
            parent: None,
            resolution,
        });
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Syntax node construction preserves source order across token kinds."
    )]
    fn build(model: &SourceModel) -> Self {
        let source = model.source();
        let mut result = Self {
            cst: Cst::lex(source, false, model.lexical_protection()),
            nodes: Vec::new(),
            first_child: Vec::new(),
            next_sibling: Vec::new(),
        };
        result.add(
            NodeKind::Document,
            0..source.len(),
            0..source.len(),
            Resolution::Resolved,
        );
        for (index, decl) in model.declarations().iter().enumerate() {
            let resolution = if decl.signature.is_some() {
                Resolution::Resolved
            } else {
                Resolution::UnknownSignature
            };
            result.add(
                NodeKind::Definition(index),
                decl.span.clone(),
                decl.body.clone(),
                resolution,
            );
            result.add(
                NodeKind::Replacement,
                decl.body.clone(),
                decl.body.clone(),
                Resolution::Resolved,
            );
        }
        for (index, decl) in model.environment_declarations().iter().enumerate() {
            result.add(
                NodeKind::EnvironmentDefinition(index),
                decl.span.clone(),
                decl.span.clone(),
                Resolution::Resolved,
            );
            for body in &decl.bodies {
                result.add(
                    NodeKind::Replacement,
                    body.clone(),
                    body.clone(),
                    Resolution::Resolved,
                );
            }
        }
        for cond in model.conditionals() {
            for (index, branch) in cond.branches.iter().enumerate() {
                result.add(
                    NodeKind::Branch(index),
                    branch.clone(),
                    branch.clone(),
                    Resolution::Resolved,
                );
            }
        }
        let mut root_seen = false;
        if let Some((_, blocks)) = &model.structure {
            for block in blocks {
                if matches!(
                    block.kind,
                    BlockKind::Command
                        | BlockKind::Group
                        | BlockKind::MandatoryArgument
                        | BlockKind::OptionalArgument
                ) {
                    continue;
                }
                if !root_seen
                    && block.kind == BlockKind::Environment
                    && block.name == "document"
                    && block.parent.is_none()
                {
                    root_seen = true;
                    let start = block.begin.start;
                    if start != 0 {
                        result.add(NodeKind::Preamble, 0..start, 0..start, Resolution::Resolved);
                    }
                    if block.end.end < source.len() && !block.end.is_empty() {
                        let range = block.end.end..source.len();
                        result.add(
                            NodeKind::Inactive,
                            range.clone(),
                            range,
                            Resolution::Resolved,
                        );
                    }
                }
                let span =
                    block.begin.start..block.end.end.max(block.body.end).max(block.begin.end);
                result.add(
                    NodeKind::Structure(block.kind),
                    span,
                    block.body.clone(),
                    Resolution::Resolved,
                );
            }
        }
        result.leaves(model);
        for diagnostic in model
            .diagnostics()
            .iter()
            .filter(|d| d.severity == crate::Severity::Error)
        {
            result.add(
                NodeKind::Error,
                diagnostic.span.clone(),
                diagnostic.span.clone(),
                Resolution::Malformed,
            );
        }
        result.link();
        result
    }

    fn link(&mut self) {
        self.nodes
            .sort_by_key(|n| (n.span.start, Reverse(n.span.end)));
        let mut parents = Vec::<usize>::new();
        let mut last_child = vec![usize::MAX; self.nodes.len()];
        self.first_child.resize(self.nodes.len(), usize::MAX);
        self.next_sibling.resize(self.nodes.len(), usize::MAX);
        for i in 0..self.nodes.len() {
            let span = &self.nodes[i].span;
            while let Some(&p) = parents.last() {
                let parent = &self.nodes[p];
                if parent.span.end >= span.end && (span.start < parent.span.end || p == 0) {
                    break;
                }
                parents.pop();
            }
            self.nodes[i].parent = parents.last().copied();
            if let Some(&parent) = parents.last() {
                if last_child[parent] == usize::MAX {
                    self.first_child[parent] = i;
                } else {
                    self.next_sibling[last_child[parent]] = i;
                }
                last_child[parent] = i;
            }
            if !self.nodes[i].span.is_empty() {
                parents.push(i);
            }
        }
    }

    fn leaves(&mut self, model: &SourceModel) {
        let mut reader = ArgumentReader::new(model.source());
        let mut declaration_end = 0;
        let mut declarations = model.declarations().iter().peekable();
        let mut environments = model.environment_declarations().iter().peekable();
        for error in self.cst.errors() {
            self.nodes.push(LatexNode {
                kind: NodeKind::Error,
                span: error.range.clone(),
                body: error.range.clone(),
                parent: None,
                resolution: Resolution::Malformed,
            });
        }
        for index in 0..self.cst.tokens.len() {
            let token = &self.cst.tokens[index];
            let range = token.range.clone();
            let at = range.start;
            while let Some(d) = declarations.next_if(|d| d.span.start <= at) {
                declaration_end = declaration_end.max(d.span.end);
            }
            while let Some(d) = environments.next_if(|d| d.span.start <= at) {
                declaration_end = declaration_end.max(d.span.end);
            }
            match token.kind {
                Kind::Open => {
                    if let Some(close) = self.cst.matching(index) {
                        let end = &self.cst.tokens[close].range;
                        self.add(
                            NodeKind::Group,
                            at..end.end,
                            range.end..end.start,
                            Resolution::Resolved,
                        );
                    }
                }
                Kind::Comment => self.add(
                    NodeKind::Comment,
                    range.clone(),
                    range,
                    Resolution::Resolved,
                ),
                Kind::Verbatim => {
                    self.add(NodeKind::Literal, range.clone(), range, Resolution::Opaque);
                }
                Kind::Word | Kind::Symbol if at >= declaration_end => {
                    if syntax::is_protected(at, model.protected_ranges()) {
                        continue;
                    }
                    let name = token.control(model.source()).expect("control token");
                    let rule = model.invocation_rule(at);
                    if rule.is_none()
                        && let Some(end) =
                            syntax::let_declaration_end(model.source(), name, range.end)
                    {
                        declaration_end = end;
                        self.add(NodeKind::Binding, at..end, range, Resolution::Resolved);
                    } else {
                        self.call(model, range, rule, &mut reader);
                    }
                }
                _ => (),
            }
        }
    }

    fn call(
        &mut self,
        model: &SourceModel,
        token: Range<usize>,
        rule: Option<&InvocationRule>,
        reader: &mut ArgumentReader<'_>,
    ) {
        let source = model.source();
        let at = token.start;
        let (name, cursor) = rule.map_or_else(
            || {
                let mut spelling = source[token.clone()].chars();
                spelling.next();
                (spelling.as_str(), token.end)
            },
            |rule| (rule.name.as_str(), rule.span.end),
        );
        let mut end = cursor;
        let mut resolution = Resolution::Resolved;
        let mut operands: Cow<'_, [ArgumentSlot]> = Cow::Borrowed(&[]);
        if let Some(slots) = model.invocation_argument_ranges_at(at) {
            operands = Cow::Borrowed(slots);
            end = slots.iter().fold(end, |end, slot| end.max(slot.range.end));
        } else if let Some((environment, _, after)) =
            syntax::env_after_command(source, name, cursor)
        {
            end = after;
            if name == "begin" {
                let header = if let Some(args) = model.environment_arguments_at(at) {
                    Some(read_arguments(reader, end, args))
                } else {
                    crate::packages::context_header_signature(
                        environment,
                        &model.invocation_context_at(at),
                    )
                    .map(|shape| scan(reader, end, shape))
                };
                match header {
                    Some(Some((finish, args))) => {
                        end = finish;
                        operands = Cow::Owned(args);
                    }
                    Some(None) => resolution = Resolution::Partial,
                    None => (),
                }
            }
        } else if let Some(rule) = rule {
            match &rule.meaning {
                RuleMeaning::Arguments(args) => {
                    let start = if rule.origin == RuleOrigin::Builtin
                        || model.constructed_commands().get(at).is_some()
                    {
                        cursor
                    } else {
                        token.end
                    };
                    if let Some((finish, slots)) = read_arguments(reader, start, args) {
                        operands = Cow::Owned(slots);
                        end = finish;
                    } else {
                        resolution = Resolution::Partial;
                    }
                }
                RuleMeaning::Unknown => {
                    resolution = rule
                        .expansion
                        .as_ref()
                        .map_or(Resolution::Dynamic, |e| e.resolution);
                }
                _ => (),
            }
        } else if let Some(signature) = crate::math_layout::command_signature(name) {
            if let Some((finish, slots)) = scan(reader, cursor, signature.shape) {
                operands = Cow::Owned(slots);
                end = finish;
            } else {
                resolution = Resolution::Partial;
            }
        } else if model.boundary_at(at).is_none()
            && !matches!(
                name,
                "fi" | "else"
                    | "or"
                    | "begingroup"
                    | "endgroup"
                    | "relax"
                    | "par"
                    | "ExplSyntaxOn"
                    | "ExplSyntaxOff"
                    | "makeatletter"
                    | "makeatother"
            )
        {
            resolution = Resolution::UnknownCommand;
        }
        self.add(NodeKind::Call, at..end, token, resolution);
        for argument in operands.iter() {
            self.add(
                NodeKind::Argument {
                    slot: argument.slot,
                    role: argument_role(model, rule, name, argument),
                },
                argument.range.clone(),
                argument.body.clone(),
                Resolution::Resolved,
            );
        }
    }
}

fn argument_role(
    model: &SourceModel,
    rule: Option<&InvocationRule>,
    name: &str,
    argument: &ArgumentSlot,
) -> ArgumentRole {
    if syntax::is_protected(argument.range.start, model.stored_argument_ranges()) {
        return ArgumentRole::Stored;
    }
    let mut target = name;
    let mut index = argument.slot;
    if let Some(rule) = rule.filter(|rule| rule.origin != RuleOrigin::Builtin) {
        let Some(step) = rule.expansion.as_ref().and_then(|e| e.steps.last()) else {
            return ArgumentRole::Inherited;
        };
        let Some(slot) = step.inputs.iter().position(|&i| i == Some(index)) else {
            return ArgumentRole::Inherited;
        };
        if step.site.is_some() {
            return ArgumentRole::Inherited;
        }
        target = &step.target;
        index = slot;
    }
    if target == "includegraphics" {
        return if model.source()[argument.range.clone()].starts_with('[') {
            ArgumentRole::Keys
        } else {
            ArgumentRole::Path
        };
    }
    if super::printed_command(target) {
        return ArgumentRole::Text;
    }
    if matches!(target, "textcolor" | "colorbox" | "href") {
        return if index == 2 {
            ArgumentRole::Text
        } else {
            ArgumentRole::Literal
        };
    }
    match crate::math_layout::command_signature(target)
        .and_then(|s| s.domains.as_bytes().get(index))
    {
        Some(b'M') => ArgumentRole::Math,
        Some(b'T') => ArgumentRole::Text,
        Some(b'U') => ArgumentRole::Literal,
        _ => ArgumentRole::Inherited,
    }
}
