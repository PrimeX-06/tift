use super::BoundaryIndex;
use crate::config::BreakMode;
use crate::edit_plan::EditOrigin;
use crate::syntax::{self, SharedBlock as Block};
use std::collections::HashSet;

pub(super) struct RowBreak {
    pub(super) position: usize,
    pub(super) mode: BreakMode,
    pub(super) before: bool,
    pub(super) origin: EditOrigin,
}

impl RowBreak {
    const fn before(position: usize, mode: BreakMode, origin: EditOrigin) -> Self {
        Self {
            position,
            mode,
            before: true,
            origin,
        }
    }

    const fn after(position: usize, mode: BreakMode, origin: EditOrigin) -> Self {
        Self {
            position,
            mode,
            before: false,
            origin,
        }
    }
}

struct TableCommand<'a, 's> {
    source: &'a str,
    token: &'a syntax::LayoutToken,
    block: &'a Block,
    index: &'a BoundaryIndex<'a, 's>,
    owner: usize,
    declared_environments: &'a HashSet<String>,
    declared_commands: &'a HashSet<String>,
}

impl TableCommand<'_, '_> {
    fn name(&self) -> &str {
        &self.source[self.token.span.start + 1..self.token.span.end]
    }
    fn automatic_row(&self) -> bool {
        let config = self.index.config;
        let block = self.block;
        !self.index.filecontents_ancestors[self.owner]
            && !self.declared_environments.contains(block.name.as_str())
            && !config
                .config
                .syntax
                .environment_arguments
                .contains_key(block.name.as_str())
            && config
                .config
                .breaks
                .rule("environment", &block.name)
                .is_some_and(|rule| rule.row == BreakMode::Line)
    }

    fn index_marker(&self, output: &mut Vec<RowBreak>) {
        let name = self.name();
        if !matches!(name, "item" | "subitem" | "subsubitem" | "indexspace")
            || self.block.name != "theindex"
        {
            return;
        }
        let config = &self.index.config.config;
        if self.index.filecontents_ancestors[self.owner]
            || self.declared_environments.contains("theindex")
            || config.syntax.environment_arguments.contains_key("theindex")
            || config
                .protect
                .environments
                .iter()
                .any(|env| env == "theindex")
            || self.declared_commands.contains(name)
            || config.syntax.commands.contains_key(name)
            || config.breaks.rules.contains_key(name)
            || config
                .protect
                .commands
                .iter()
                .any(|command| command == name)
            || config
                .breaks
                .rule("environment", "theindex")
                .is_none_or(|rule| rule.row != BreakMode::Line)
        {
            return;
        }

        let start = self.token.span.start;
        let prefix = &self.source[self.block.body.start..start];
        let mode = if prefix
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_whitespace)
        {
            BreakMode::Line
        } else {
            BreakMode::CommentLine
        };
        output.push(RowBreak::before(start, mode, EditOrigin::TableRow));
    }

    fn spaced_marker(&self, in_bibitem: bool, output: &mut Vec<RowBreak>) {
        let name = self.name();
        let signature = match (self.block.name.as_str(), name) {
            ("multicols" | "multicols*", "columnbreak") | ("frame", "pause") => "o",
            ("thebibliography", "newblock") if in_bibitem => "",
            ("columns", "column")
                if self.index.analysis.model().document_class() == Some("beamer") =>
            {
                "dog"
            }
            ("overprint", "onslide")
                if self.index.analysis.model().document_class() == Some("beamer")
                    && self.source[self.token.span.end..].starts_with('<') =>
            {
                "d"
            }
            _ => return,
        };
        let config = &self.index.config.config;
        if !self.automatic_row()
            || self.declared_commands.contains(name)
            || config.syntax.commands.contains_key(name)
            || config.breaks.rules.contains_key(name)
            || config
                .protect
                .commands
                .iter()
                .any(|command| command == name)
        {
            return;
        }
        let start = self.token.span.start;
        let input = &self.source[..self.block.body.end];
        let adjacent_newblock = name == "newblock"
            && in_bibitem
            && !input.as_bytes()[..start]
                .last()
                .is_some_and(u8::is_ascii_whitespace);
        if !adjacent_newblock
            && !input.as_bytes()[..start]
                .last()
                .is_some_and(u8::is_ascii_whitespace)
        {
            return;
        }

        let command_end = self.token.span.end;
        let end = if matches!(name, "column" | "onslide") {
            super::signature_argument_ranges(input, command_end..input.len(), signature.bytes())
                .last()
                .filter(|argument| name != "column" || input.as_bytes()[argument.start] == b'{')
                .map(|argument| argument.end)
        } else {
            syntax::arguments::signature_end(input, command_end, signature)
        };
        let Some(end) = end else { return };
        if name == "onslide" && input[crate::trivia::skip(input, end)..].starts_with('{') {
            return;
        }
        if !input
            .as_bytes()
            .get(end)
            .is_some_and(u8::is_ascii_whitespace)
        {
            return;
        }

        output.push(RowBreak::before(
            start,
            if adjacent_newblock {
                BreakMode::CommentLine
            } else {
                BreakMode::Line
            },
            EditOrigin::TableRow,
        ));
        if !matches!(name, "newblock" | "column" | "onslide") {
            output.push(RowBreak::after(end, BreakMode::Line, EditOrigin::TableRow));
        }
    }

    fn codebox(&self, output: &mut Vec<RowBreak>) {
        let source = self.source;
        let block = self.block;
        let token = self.token;
        let index = self.index;
        let declared_commands = self.declared_commands;
        let declared_environments = self.declared_environments;
        let config = self.index.config;
        let name = self.name();
        if matches!(name, "li" | "zi")
            && block.name.as_str() == "codebox"
            && !index.filecontents_ancestors[self.owner]
            && !declared_commands.contains(name)
            && !declared_environments.contains("codebox")
            && !config.config.syntax.commands.contains_key(name)
            && !config
                .config
                .syntax
                .environment_arguments
                .contains_key("codebox")
            && !config.config.breaks.rules.contains_key(name)
            && config
                .config
                .breaks
                .rule("environment", "codebox")
                .is_some_and(|rule| rule.row == BreakMode::Line)
        {
            let context = index
                .analysis
                .model()
                .invocation_context_at(token.span.start);
            if context.has_package("clrscode3e") && !context.possibly_has_package("codebox") {
                let mode = if source.as_bytes()[token.span.start - 1].is_ascii_whitespace() {
                    BreakMode::Line
                } else {
                    BreakMode::CommentLine
                };
                output.push(RowBreak::before(
                    token.span.start,
                    mode,
                    EditOrigin::TableRow,
                ));
            }
        }
    }

    fn placed_objects(
        &self,
        previous_object: &mut Option<(usize, usize)>,
        output: &mut Vec<RowBreak>,
    ) -> Option<usize> {
        let token = self.token;
        let name = self.name();
        if (matches!(
            name,
            "ganttnewline"
                | "gantttitle"
                | "gantttitlelist"
                | "ganttbar"
                | "ganttlinkedbar"
                | "ganttgroup"
                | "ganttlinkedgroup"
                | "ganttmilestone"
                | "ganttlinkedmilestone"
                | "ganttlink"
                | "declinst"
                | "declinst*"
                | "class"
                | "Vertices"
                | "Edges"
                | "addlegendentry"
                | "addlegendentryexpanded"
                | "Vertex"
                | "Edge"
                | "addlegendimage"
                | "ffigbox"
                | "ttabbox"
                | "floatbox"
                | "fcapside"
                | "depedge"
                | "deproot"
                | "wordgroup"
                | "groupedge"
                | "put"
                | "multiput"
        ) || crate::packages::tikz_utilities::tkz_euclide_signature(name).is_some())
            && token.span.end <= self.block.body.end
            && self.automatic_row()
        {
            return self.record_object(previous_object, output);
        }
        None
    }

    fn record_object(
        &self,
        previous_object: &mut Option<(usize, usize)>,
        output: &mut Vec<RowBreak>,
    ) -> Option<usize> {
        let source = self.source;
        let block = self.block;
        let token = self.token;
        let index = self.index;
        let declared_commands = self.declared_commands;
        let config = self.index.config;
        let name = self.name();
        let known = |name: &str| {
            !declared_commands.contains(name)
                && !config.config.syntax.commands.contains_key(name)
                && !config.config.breaks.rules.contains_key(name)
                && !config
                    .config
                    .protect
                    .commands
                    .iter()
                    .any(|command| command == name)
        };
        if known(name) && (name != "declinst*" || known("declinst")) {
            let context = index
                .analysis
                .model()
                .invocation_context_at(token.span.start);
            let input = &source[..block.body.end];
            if name == "ganttnewline"
                && block.name.as_str() == "ganttchart"
                && context.has_package("pgfgantt")
                && let Some(end) = syntax::arguments::signature_end(input, token.span.end, "o")
                && let Some(next) = input[end..]
                    .trim_start_matches([' ', '\t'])
                    .as_bytes()
                    .first()
                && !matches!(next, b'\r' | b'\n' | b'%')
            {
                let mode = if input.as_bytes()[end].is_ascii_whitespace() {
                    BreakMode::Line
                } else {
                    BreakMode::CommentLine
                };
                output.push(RowBreak::after(end, mode, EditOrigin::TableRow));
            } else if let Some(end) = crate::packages::circuits_timing::sibling_end(
                input,
                token.span.end,
                &block.name,
                name,
                &context,
                known,
            )
            .or_else(|| {
                crate::packages::placed_object_layout::sibling_end(
                    input,
                    token.span.start,
                    token.span.end,
                    &block.name,
                    name,
                    &context,
                )
            }) {
                if let Some((parent, last)) = *previous_object
                    && self.owner == parent
                    && (last < token.span.start
                        || block.name != "picture"
                            && (block.name != "ganttchart" || name == "ganttlink")
                            && !matches!(
                                name,
                                "Vertices" | "Edges" | "addlegendentry" | "addlegendentryexpanded"
                            )
                            && last == token.span.start)
                    && source[last..token.span.start]
                        .bytes()
                        .all(|byte| matches!(byte, b' ' | b'\t'))
                {
                    let mode = if last == token.span.start {
                        BreakMode::CommentLine
                    } else {
                        BreakMode::Line
                    };
                    output.push(RowBreak::before(
                        token.span.start,
                        mode,
                        EditOrigin::TableRow,
                    ));
                }
                *previous_object = Some((self.owner, end));
                return Some(end);
            }
        }
        None
    }

    fn proof(&self, output: &mut Vec<RowBreak>) {
        let source = self.source;
        let block = self.block;
        let token = self.token;
        let index = self.index;
        let declared_commands = self.declared_commands;
        let config = self.index.config;
        if matches!(
            block.name.as_str(),
            "prooftree" | "mathpar" | "mathparpagebreakable"
        ) && self.automatic_row()
        {
            let name = &source[token.span.start + 1..token.span.end];
            let proof_name = index
                .analysis
                .model()
                .invocation_rule(token.span.start)
                .filter(|rule| {
                    rule.origin == crate::source_model::RuleOrigin::Builtin && rule.name != name
                })
                .map(|rule| rule.name.as_str());
            let recognized = proof_name.is_some() || !declared_commands.contains(name);
            if recognized
                && !config.config.syntax.commands.contains_key(name)
                && let Some((before, after)) = crate::packages::scientific::proof_statement_break(
                    &block.name,
                    proof_name.unwrap_or(name),
                    &index
                        .analysis
                        .model()
                        .invocation_context_at(token.span.start),
                    !source.as_bytes()[token.span.start - 1].is_ascii_whitespace(),
                )
            {
                output.push(RowBreak::before(
                    token.span.start,
                    before,
                    EditOrigin::TableRow,
                ));
                if after {
                    output.push(RowBreak::after(
                        token.span.end,
                        BreakMode::Line,
                        EditOrigin::TableRow,
                    ));
                }
            }
        }
    }

    fn structural_row(&self, output: &mut Vec<RowBreak>, skip_until: &mut usize) -> bool {
        let name = syntax::unstarred(self.name());
        let environment = self.block.name.as_str();
        let config = self.index.config;
        let recognized = match name {
            "kill" => {
                environment == "longtable"
                    && self.name() == "kill"
                    && crate::alignment::default_longtable_break(config)
            }
            "intertext" | "shortintertext" => matches!(
                environment.trim_end_matches('*'),
                "align" | "alignat" | "flalign" | "xalignat" | "gather"
            ),
            "shortvdotswithin" | "ArrowBetweenLines" => {
                crate::alignment::mathtools_display(environment)
            }
            "MTFlushSpaceAbove" | "MTFlushSpaceBelow" => {
                crate::alignment::mathtools_display(environment)
                    && crate::alignment::flush_markers_enabled(
                        self.index.analysis,
                        config,
                        self.token.span.start,
                    )
            }
            _ => false,
        };
        if !recognized
            || !self.automatic_row()
            || self.declared_commands.contains(name)
            || config.config.syntax.commands.contains_key(name)
        {
            return false;
        }
        if name == "kill" {
            output.push(RowBreak::after(
                self.token.span.end,
                BreakMode::Line,
                EditOrigin::TableRow,
            ));
        } else if let Some(end) = crate::alignment::equation_separator_end(
            &self.source[..self.block.body.end],
            self.name(),
            self.token.span.end,
        ) {
            output.push(RowBreak::before(
                self.token.span.start,
                BreakMode::Line,
                EditOrigin::TableRow,
            ));
            output.push(RowBreak::after(end, BreakMode::Line, EditOrigin::TableRow));
            *skip_until = end;
        }
        true
    }

    fn horizontal_rule(&self, output: &mut Vec<RowBreak>) -> Option<usize> {
        let source = self.source;
        let block = self.block;
        let token = self.token;
        let index = self.index;
        let declared_commands = self.declared_commands;
        let declared_environments = self.declared_environments;
        let config = self.index.config;
        if !(crate::packages::tables::is_table(&block.name)
            || crate::packages::environments::column_spec_slot(&block.name).is_some())
        {
            return None;
        }
        let (name, _) = syntax::command_at(source, token.span.start)?;
        let named = config
            .config
            .breaks
            .rules
            .get(name)
            .or_else(|| config.config.breaks.categories.get("table-rule"));
        if named.is_none()
            && (declared_environments.contains(block.name.as_str())
                || declared_commands.contains(name)
                || config.config.syntax.commands.contains_key(name)
                || index.filecontents_ancestors[self.owner])
        {
            return None;
        }
        let mut end = crate::packages::table_rules::rule_end(
            source,
            token.span.start,
            block.body.end,
            &block.name,
        )?;
        // When ranges share a physical line, give the group a single
        // pair of boundaries. A named break rule takes precedence.
        let tabularray = crate::packages::tables::is_tabularray(&block.name);
        let merge_cmidrules = named.is_none()
            && !config.config.breaks.split_cmidrules
            && if tabularray {
                matches!(name, "cmidrule" | "cmidrulemore")
            } else {
                name == "cmidrule"
            };
        if merge_cmidrules {
            loop {
                let rest = source[end..block.body.end].trim_start_matches([' ', '\t']);
                let next = block.body.end - rest.len();
                let Some((next_name, _)) = syntax::command_at(source, next) else {
                    break;
                };
                let is_cmidrule = if tabularray {
                    matches!(next_name, "cmidrule" | "cmidrulemore")
                } else {
                    next_name == "cmidrule"
                };
                if !is_cmidrule {
                    break;
                }
                let Some(close) = crate::packages::table_rules::rule_end(
                    source,
                    next,
                    block.body.end,
                    &block.name,
                ) else {
                    break;
                };
                end = close;
            }
        }
        let (before, after) = if let Some(rule) = named {
            (rule.begin, rule.after)
        } else {
            let rule = config.config.breaks.rule("environment", &block.name)?;
            (rule.row, rule.row)
        };
        let origin = if config.config.breaks.rules.contains_key(name) {
            EditOrigin::Named
        } else if named.is_some() {
            EditOrigin::Category
        } else if config.config.breaks.rules.contains_key(block.name.as_str()) {
            EditOrigin::Named
        } else if config.config.breaks.categories.contains_key("environment") {
            EditOrigin::Category
        } else {
            EditOrigin::TableRule
        };
        output.push(RowBreak::before(token.span.start, before, origin));
        output.push(RowBreak::after(end, after, origin));
        Some(end)
    }
}

pub(super) fn table_rule_boundaries(
    source: &str,
    tokens: &[syntax::LayoutToken],
    blocks: &[Block],
    declared_environments: &std::collections::HashSet<String>,
    declared_commands: &std::collections::HashSet<String>,
    index: &BoundaryIndex<'_, '_>,
) -> Vec<RowBreak> {
    use syntax::TokenKind;
    let environments = index.environments();
    let mut stack = Vec::new();
    let brackets = index.brackets();
    let mut depth = 0usize;
    let mut skip_until = 0;
    let mut output = Vec::new();
    let mut previous_object = None;
    let mut bibliography_items = HashSet::new();
    for token in tokens {
        if token.span.start < skip_until {
            continue;
        }
        match token.kind {
            TokenKind::BeginEnvironment => {
                if let Some(&i) = environments.get(&token.span.start) {
                    skip_until = index.header(i);
                    stack.push((i, depth, skip_until));
                }
            }
            TokenKind::EndEnvironment => {
                if stack
                    .last()
                    .is_some_and(|&(i, _, _)| blocks[i].end.start == token.span.start)
                {
                    stack.pop();
                }
            }
            TokenKind::OpenBrace
            | TokenKind::CloseBrace
            | TokenKind::OpenBracket
            | TokenKind::CloseBracket => {
                super::update_delimiter_depth(&mut depth, token, brackets);
            }
            TokenKind::Command => {
                let Some(&mut (owner, baseline, ref mut row_start)) = stack.last_mut() else {
                    continue;
                };
                if depth != baseline {
                    continue;
                }
                let command = TableCommand {
                    source,
                    token,
                    owner,
                    block: &blocks[owner],
                    index,
                    declared_commands,
                    declared_environments,
                };
                if matches!(command.name(), "SetRow" | "SetRows")
                    && crate::trivia::skip_until(source, *row_start, token.span.start)
                        != token.span.start
                {
                    continue;
                }
                if matches!(command.name(), "\\" | "tabularnewline" | "tabularnewline*")
                    && crate::packages::tables::is_tabularray(&blocks[owner].name)
                {
                    *row_start = super::row_terminator_end(
                        source,
                        token.span.end,
                        blocks[owner].body.end,
                        !command.name().ends_with('*'),
                    );
                }
                command.index_marker(&mut output);
                if command.name() == "bibitem" && blocks[owner].name == "thebibliography" {
                    bibliography_items.remove(&owner);
                    if !declared_commands.contains("bibitem")
                        && !index.config.config.syntax.commands.contains_key("bibitem")
                        && syntax::arguments::signature_end(
                            &source[..blocks[owner].body.end],
                            token.span.end,
                            "om",
                        )
                        .is_some()
                    {
                        bibliography_items.insert(owner);
                    }
                }
                command.spaced_marker(bibliography_items.contains(&owner), &mut output);
                command.codebox(&mut output);
                if let Some(end) = command.placed_objects(&mut previous_object, &mut output) {
                    skip_until = end;
                }
                command.proof(&mut output);
                if !command.structural_row(&mut output, &mut skip_until)
                    && let Some(end) = command.horizontal_rule(&mut output)
                {
                    *row_start = end;
                    skip_until = end;
                }
            }
            _ => (),
        }
    }
    output
}
