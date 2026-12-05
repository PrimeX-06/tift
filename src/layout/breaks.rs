use super::{BoundaryIndex, opening_line, table_breaks};
use crate::config::{BoundaryRules, BreakMode, LineEnding};
use crate::edit_plan::{EditOrigin, EditPlan};
use crate::parse_context::ParseContext;
use crate::syntax::{self, BlockKind, SharedBlock as Block};
use crate::{CompiledConfig, FormatError};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::ops::Range;

#[derive(Clone, Copy)]
struct BreakRequest {
    mode: BreakMode,
    origin: EditOrigin,
}

impl Default for BreakRequest {
    fn default() -> Self {
        Self {
            mode: BreakMode::Preserve,
            origin: EditOrigin::Layout,
        }
    }
}

#[derive(Default)]
struct Boundary {
    before: BreakRequest,
    after: BreakRequest,
}

#[derive(Default)]
struct Boundaries<'a> {
    entries: BTreeMap<usize, Boundary>,
    edits: EditPlan<'a>,
    preserved_path_begins: HashSet<usize>,
}

struct BreakLayout<'a, 's> {
    source: &'a str,
    blocks: &'a [Block],
    tokens: &'a [syntax::Token],
    protected: &'a [Range<usize>],
    index: BoundaryIndex<'a, 's>,
    paragraph_ends: HashSet<usize>,
}

pub(super) fn apply_breaks<'s>(
    source: &'s str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
    history: Option<&mut crate::edit_plan::EditHistory>,
) -> Result<Cow<'s, str>, FormatError> {
    if config.config.breaks.rules.is_empty()
        && config.config.breaks.categories.is_empty()
        && !source.contains("\\begin")
        && !source.contains("\\foreach")
        && !source.contains("\\tikz")
        && !source.contains("substack")
        && !source.contains(r"\schemestart")
        && config.config.syntax.environment_aliases.is_empty()
        && config.config.syntax.inferred_environment_aliases.is_empty()
        && config.config.syntax.environment_alias_events.is_empty()
    {
        return Ok(source.into());
    }
    let parsed = parsing.snapshot(source, true, true)?;
    let protected = &parsed.protected;
    let analysis = &parsed.analysis(&config.config);
    let tokens = parsed.tokens.as_ref().expect("parsed tokens");
    let mut blocks: Cow<'_, [Block]> =
        Cow::Borrowed(parsed.blocks.as_deref().expect("parsed structure"));
    let verbatim = syntax::verbatim_blocks_with_ranges(source, protected);
    if !verbatim.is_empty() {
        blocks.to_mut().extend(verbatim);
    }
    let declared_commands = analysis.declared_commands();
    let boundary_index = BoundaryIndex::new(source, &blocks, config, analysis);
    let paragraph_ends = blocks
        .iter()
        .filter(|block| {
            matches!(block.kind, BlockKind::Command | BlockKind::Heading)
                && super::is_paragraph_caption(block.name.trim_end_matches('*'))
                && !declared_commands.contains(block.name.trim_end_matches('*'))
                && !config
                    .config
                    .syntax
                    .commands
                    .contains_key(block.name.trim_end_matches('*'))
        })
        .filter_map(|block| super::paragraph_command_end(source, block))
        .collect();
    let ending = super::preferred_ending(source, config);
    // New boundaries on a mixed-ending line inherit that line's ending. This
    // also keeps rewrap stable when it rejoins a command split in this stage.
    let local_newlines = (config.config.output.line_ending == LineEnding::Preserve
        && source.contains("\r\n"))
    .then(|| parsed.document.newlines());
    let layout = BreakLayout {
        source,
        blocks: &blocks,
        tokens,
        protected,
        index: boundary_index,
        paragraph_ends,
    };
    let mut plan = Boundaries::default();
    if config.config.indent.algpseudocode && source.contains("algorithmic") {
        for block in blocks
            .iter()
            .filter(|block| block.kind == BlockKind::Verbatim && block.name == "algorithmic")
        {
            for gap in
                crate::packages::code_algorithms::statement_breaks(source, block, config, analysis)
            {
                plan.edits.replace(gap, ending);
            }
        }
    }
    for (block_index, block) in blocks.iter().enumerate() {
        layout.block_boundaries(block_index, block, &mut plan);
    }
    layout.package_boundaries(&mut plan);
    plan.render(source, protected, ending, local_newlines)
        .resolve_priorities()
        .apply_borrowing_recorded(source, history)
}

impl<'a> Boundaries<'a> {
    fn record(&mut self, pos: usize, mode: BreakMode, before: bool, origin: EditOrigin) {
        if mode == BreakMode::Preserve {
            return;
        }
        let entry = self.entries.entry(pos).or_default();
        // A tight TikZ path needs a comment to avoid introducing a TeX space.
        // Its comment line also satisfies a configured line on the other side.
        if origin == EditOrigin::TikzPath
            && before
            && mode == BreakMode::CommentLine
            && entry.after.mode == BreakMode::Line
        {
            entry.after.mode = BreakMode::CommentLine;
        }
        let side = if before {
            &mut entry.before
        } else {
            &mut entry.after
        };
        if origin.priority() >= side.origin.priority() {
            *side = BreakRequest { mode, origin };
        }
    }

    fn render(
        mut self,
        source: &'a str,
        protected: &[Range<usize>],
        ending: &'a str,
        local_newlines: Option<&[usize]>,
    ) -> EditPlan<'a> {
        for (&position, boundary) in &self.entries {
            for (before, BreakRequest { mode, origin }) in
                [(true, boundary.before), (false, boundary.after)]
            {
                if mode == BreakMode::Preserve {
                    continue;
                }
                let mut start = position;
                let mut end = position;
                if before {
                    while start > 0 && source.as_bytes()[start - 1].is_ascii_whitespace() {
                        start -= 1;
                    }
                } else {
                    while end < source.len() && source.as_bytes()[end].is_ascii_whitespace() {
                        end += 1;
                    }
                }
                let at_protected_start = before
                    && protected
                        .get(protected.partition_point(|range| range.start < position))
                        .is_some_and(|range| range.start == position);
                if syntax::overlaps(&(start..end), protected)
                    || syntax::is_protected(position, protected) && !at_protected_start
                {
                    continue;
                }
                let whitespace = &source[start..end];
                let ending = local_newlines
                    .as_ref()
                    .and_then(|positions| {
                        memchr::memchr(b'\n', whitespace.as_bytes())
                            .map(|offset| start + offset)
                            .or_else(|| {
                                positions
                                    .get(positions.partition_point(|&pos| pos < position))
                                    .or_else(|| positions.last())
                                    .copied()
                            })
                    })
                    .map_or(ending, |pos| {
                        if pos > 0 && source.as_bytes()[pos - 1] == b'\r' {
                            "\r\n"
                        } else {
                            "\n"
                        }
                    });
                let already_satisfied = match mode {
                    BreakMode::Line | BreakMode::CommentLine => whitespace.contains('\n'),
                    BreakMode::BlankLine => whitespace.matches('\n').count() >= 2,
                    _ => false,
                };
                if already_satisfied {
                    // Keep a configured boundary ahead of conflicting lower-priority
                    // edits even if its own replacement would be a no-op.
                    if origin.priority() > 0 {
                        self.edits.replace_from(origin, start..end, whitespace);
                    }
                    continue;
                }
                let replacement = match mode {
                    BreakMode::Preserve => unreachable!(),
                    BreakMode::Join => {
                        // A comment immediately before this boundary owns its newline.
                        let line = source[..start].rsplit('\n').next().unwrap_or("");
                        if super::comment_position(line).is_some() {
                            continue;
                        }
                        if whitespace.is_empty() {
                            "".into()
                        } else {
                            " ".into()
                        }
                    }
                    BreakMode::Line | BreakMode::CommentLine
                        if !before && source[end..].starts_with('%') =>
                    {
                        continue;
                    }
                    BreakMode::Line => ending.into(),
                    BreakMode::CommentLine => Cow::Owned(format!("%{ending}")),
                    BreakMode::BlankLine | BreakMode::ResetBlankLine => {
                        Cow::Owned(ending.repeat(2))
                    }
                };
                if start == 0 && before && mode != BreakMode::Join {
                    continue;
                }
                self.edits.replace_from(origin, start..end, replacement);
            }
        }
        self.edits
    }
}

struct BlockRule<'a> {
    rule: &'a BoundaryRules,
    origin: EditOrigin,
    split_outer: bool,
    preserve_adjacency: bool,
}

impl BreakLayout<'_, '_> {
    fn block_boundaries(&self, block_index: usize, block: &Block, plan: &mut Boundaries<'_>) {
        let config = self.index.config;
        let blocks = self.blocks;
        let analysis = self.index.analysis;
        let declared_environments = analysis.declared_environments();
        let boundary_index = &self.index;
        if block.kind == BlockKind::TikzPath && block.begin.is_empty() {
            return;
        }
        let environment_argument = matches!(
            block.kind,
            BlockKind::MandatoryArgument | BlockKind::OptionalArgument
        ) && block
            .parent
            .is_some_and(|parent| blocks[parent].kind == BlockKind::Environment);
        let origin = if !environment_argument
            && config.config.breaks.rules.contains_key(block.name.as_str())
        {
            EditOrigin::Named
        } else if config
            .config
            .breaks
            .categories
            .contains_key(block.kind.category())
        {
            EditOrigin::Category
        } else {
            EditOrigin::Layout
        };
        let explicit_rule = origin.priority() > 0;
        if !explicit_rule && boundary_index.filecontents_ancestors[block_index] {
            return;
        }
        // Environment header arguments share the environment's name. Its name
        // rule belongs to the environment boundary; argument categories can
        // still explicitly request changes inside an argument.
        let rule = if environment_argument {
            config.config.breaks.categories.get(block.kind.category())
        } else {
            config
                .config
                .breaks
                .rule(block.kind.category(), &block.name)
        };
        if let Some(rule) = rule {
            let split_outer = block.kind == BlockKind::Environment
                && !explicit_rule
                && super::environment_can_split_outer_boundaries(
                    analysis,
                    block,
                    blocks,
                    config,
                    declared_environments,
                );
            let preserve_adjacency = !explicit_rule
                && (block.kind == BlockKind::Loop
                    || block.kind == BlockKind::Environment
                        && (super::source_environment_signature(
                            &block.name,
                            analysis,
                            block.begin.end,
                        )
                        .is_none()
                            || crate::package_environments::preserves_tight_whitespace(
                                &block.name,
                            )
                            || declared_environments.contains(block.name.as_str())));
            let policy = BlockRule {
                rule,
                origin,
                split_outer,
                preserve_adjacency,
            };
            self.open_block(block_index, block, &policy, plan);
            self.close_block(block, &policy, plan);
            for (is_or, branch) in &block.branches {
                plan.record(
                    branch.start,
                    if *is_or {
                        rule.or_begin
                    } else {
                        rule.else_begin
                    },
                    true,
                    origin,
                );
                plan.record(
                    branch.end,
                    if *is_or {
                        rule.or_after
                    } else {
                        rule.else_after
                    },
                    false,
                    origin,
                );
            }
        }
    }

    fn open_block(
        &self,
        block_index: usize,
        block: &Block,
        policy: &BlockRule<'_>,
        plan: &mut Boundaries<'_>,
    ) {
        let source = self.source;
        let tokens = self.tokens;
        let rule = policy.rule;
        let explicit_rule = policy.origin.priority() > 0;
        let begin_mode = if block.kind == BlockKind::Environment && !explicit_rule {
            super::automatic_environment_begin(
                source,
                block,
                tokens,
                &self.paragraph_ends,
                policy.split_outer,
            )
        } else {
            rule.begin
        };
        let begin_mode = if block.kind == BlockKind::Loop
            && !explicit_rule
            && begin_mode == BreakMode::Line
            && block.begin.start > 0
            && !source.as_bytes()[block.begin.start - 1].is_ascii_whitespace()
        {
            BreakMode::CommentLine
        } else {
            begin_mode
        };
        plan.record(block.begin.start, begin_mode, true, policy.origin);
        let body_start = self.body_start(block_index, block, policy, &mut plan.edits);
        if block.kind == BlockKind::Environment && explicit_rule && rule.body == BreakMode::Preserve
        {
            plan.preserved_path_begins.insert(crate::trivia::skip_until(
                source,
                body_start,
                block.body.end,
            ));
        }
        let body_mode = if policy.preserve_adjacency
            && rule.body == BreakMode::Line
            && source
                .as_bytes()
                .get(body_start)
                .is_some_and(|byte| !byte.is_ascii_whitespace())
        {
            BreakMode::CommentLine
        } else {
            rule.body
        };
        plan.record(body_start, body_mode, false, policy.origin);
    }

    fn body_start(
        &self,
        block_index: usize,
        block: &Block,
        policy: &BlockRule<'_>,
        edits: &mut EditPlan<'_>,
    ) -> usize {
        let source = self.source;
        let rule = policy.rule;
        let config = self.index.config;
        let analysis = self.index.analysis;
        let protected = self.protected;
        if block.kind == BlockKind::Environment {
            let header = self.index.header(block_index);
            let name = block.name.as_str();
            if matches!(name, "align" | "align*")
                && policy.origin.priority() == 0
                && rule.body == BreakMode::Line
                && let Some(end) = opening_line::label_end(&source[..block.body.end], header)
                && !syntax::overlaps(&(header..end), protected)
            {
                return end;
            }
            if policy.origin.priority() == 0
                && rule.body == BreakMode::Line
                && (super::environment_signature(name).is_none()
                    || name == "frame"
                    || crate::class_environments::preserves_tight_whitespace(name)
                        && matches!(
                            crate::class_environments::header_signature(name),
                            Some("" | "o")
                        ))
            {
                let syntax = &config.config.syntax;
                let configured = syntax.environment_arguments.contains_key(name)
                    && !syntax.inferred_environment_arguments.contains_key(name);
                let infer = !configured
                    && analysis
                        .box_arguments_at(name, block.body.start)
                        .is_none_or(|rule| rule.slots().all(|slot| slot == b'o'));
                opening_line::boundary(source, block.body.clone(), header, infer, protected, edits)
            } else {
                header
            }
        } else {
            block.begin.end
        }
    }

    fn close_block(&self, block: &Block, policy: &BlockRule<'_>, plan: &mut Boundaries<'_>) {
        let rule = policy.rule;
        let source = self.source;
        let explicit_rule = policy.origin.priority() > 0;
        if block.end.is_empty() {
            let after_mode = if block.kind == BlockKind::Loop
                && !explicit_rule
                && rule.after == BreakMode::Line
                && source
                    .as_bytes()
                    .get(block.body.end)
                    .is_some_and(|b| !b.is_ascii_whitespace())
            {
                BreakMode::CommentLine
            } else {
                rule.after
            };
            plan.record(block.body.end, after_mode, false, policy.origin);
        } else {
            let end_mode = if policy.preserve_adjacency
                && rule.end == BreakMode::Line
                && block.end.start > 0
                && !source.as_bytes()[block.end.start - 1].is_ascii_whitespace()
            {
                BreakMode::CommentLine
            } else {
                rule.end
            };
            plan.record(block.end.start, end_mode, true, policy.origin);
            let after_mode = if block.kind == BlockKind::Environment && !explicit_rule {
                super::automatic_environment_after(
                    source,
                    block,
                    self.tokens,
                    self.index.config,
                    self.index.analysis.declared_commands(),
                    policy.split_outer,
                )
            } else {
                rule.after
            };
            let after_mode = if block.kind == BlockKind::Loop
                && !explicit_rule
                && after_mode == BreakMode::Line
                && source
                    .as_bytes()
                    .get(block.end.end)
                    .is_some_and(|b| !b.is_ascii_whitespace())
            {
                BreakMode::CommentLine
            } else {
                after_mode
            };
            plan.record(block.end.end, after_mode, false, policy.origin);
        }
    }

    fn package_boundaries(&self, plan: &mut Boundaries<'_>) {
        let source = self.source;
        let blocks = self.blocks;
        let config = self.index.config;
        let analysis = self.index.analysis;
        let declared_commands = analysis.declared_commands();
        let declared_environments = analysis.declared_environments();
        let tokens = self.tokens;
        let protected = self.protected;
        if config.config.math.enabled
            && config.config.math.wrap == crate::math_layout::MathWrap::Break
            && source.contains("substack")
        {
            for (index, token) in tokens.iter().enumerate() {
                if token.kind == syntax::TokenKind::Command
                    && let name = &source[token.span.start + 1..token.span.end]
                    && (name == "substack"
                        || name == "crampedsubstack"
                            && analysis
                                .model()
                                .invocation_context_at(token.span.start)
                                .has_package("mathtools"))
                    && !declared_commands.contains(name)
                    && !config.config.syntax.commands.contains_key(name)
                    && !config.config.breaks.rules.contains_key(name)
                    && let Some(breaks) = crate::packages::math::substack_breaks(
                        source,
                        token,
                        &tokens[index + 1..],
                        config,
                    )
                {
                    for pos in breaks {
                        plan.record(pos, BreakMode::Line, false, EditOrigin::Layout);
                    }
                }
            }
        }
        if source.contains(r"\schemestart") {
            for (pos, mode, before) in crate::packages::scheme_statement_layout::boundaries(
                source, tokens, config, analysis,
            ) {
                plan.record(pos, mode, before, EditOrigin::TableRow);
            }
        }
        for (pos, mode, origin) in
            super::row_boundaries(source, tokens, blocks, declared_environments, &self.index)
        {
            plan.record(pos, mode, false, origin);
        }
        for request in table_breaks::table_rule_boundaries(
            source,
            tokens,
            blocks,
            declared_environments,
            declared_commands,
            &self.index,
        ) {
            plan.record(
                request.position,
                request.mode,
                request.before,
                request.origin,
            );
        }
        for (pos, mode, before) in crate::tikz::boundaries(source, blocks, config, protected) {
            // Only automatic path boundaries yield to an explicit environment
            // body preserve rule. Explicit path rules are recorded above.
            if before && plan.preserved_path_begins.contains(&pos) {
                continue;
            }
            plan.record(pos, mode, before, EditOrigin::TikzPath);
        }
    }
}
