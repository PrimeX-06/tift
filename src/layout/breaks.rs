mod beamer_notes;
mod beamer_overlays;
pub(super) mod command_lists;
mod examdesign;
mod preamble_groups;

use super::{BoundaryIndex, opening_line, table_breaks};
use crate::config::{BoundaryRules, BreakMode, LineEnding};
use crate::edit_plan::{EditOrigin, EditPlan};
use crate::parse_context::ParseContext;
use crate::syntax::{self, BlockKind, SharedBlock as Block};
use crate::{CompiledConfig, FileKind, FormatError};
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
    tokens: &'a [syntax::LayoutToken],
    protected: &'a [Range<usize>],
    index: BoundaryIndex<'a, 's>,
    paragraph_ends: HashSet<usize>,
    foreach_path_breaks: HashSet<usize>,
}

fn can_skip_breaks(source: &str, config: &CompiledConfig) -> bool {
    config.config.breaks.rules.is_empty()
        && config.config.breaks.categories.is_empty()
        && !source.contains("\\begin")
        && !source.contains("\\foreach")
        && !source.contains("\\tikz")
        && !has_adjacent_declaration_candidates(source)
        && !source.contains(r"\schemestart")
        && config.config.syntax.environment_aliases.is_empty()
        && config.config.syntax.inferred_environment_aliases.is_empty()
        && config.config.syntax.environment_alias_events.is_empty()
}

pub(super) fn apply_breaks<'s>(
    source: &'s str,
    kind: FileKind,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
    history: Option<&mut crate::edit_plan::EditHistory>,
) -> Result<Cow<'s, str>, FormatError> {
    if can_skip_breaks(source, config) {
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
        foreach_path_breaks: crate::tikz::foreach_path_breaks(
            source, &blocks, config, protected, analysis,
        ),
    };
    let mut plan = Boundaries::default();
    if has_adjacent_declaration_candidates(source)
        || source.contains(r"\switchcolumn")
        || source.contains(r"\listof")
        || source.contains(r"\tableofcontents")
        || source.contains(r"\pagenumbering")
        || source.contains(r"\clearpage")
        || source.contains(r"\cleardoublepage")
        || source.contains(r"\pagestyle")
        || source.contains(r"\thispagestyle")
        || source.contains(r"\frontmatter")
        || source.contains(r"\mainmatter")
        || source.contains(r"\backmatter")
        || source.contains(r"\appendix")
    {
        layout.declaration_lines(kind, &mut plan);
    }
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
    let hooks = crate::argument_layout::enumitem_keys::layout(
        source,
        config,
        parsed,
        analysis,
        &mut plan.edits,
    );
    for (block_index, block) in blocks.iter().enumerate() {
        if block.kind == BlockKind::Environment && hooks.contains(&block.begin.start) {
            continue;
        }
        layout.block_boundaries(block_index, block, &mut plan);
    }
    if config.config.beamer.breaks_for("note") {
        beamer_notes::record(&layout, &mut plan);
    }
    examdesign::record(&layout, &mut plan);
    layout.package_boundaries(&mut plan);
    beamer_overlays::record(&layout, &mut plan, ending);
    if kind == FileKind::Tex
        && config.config.preamble.groups != crate::config::PreambleGroups::Preserve
    {
        preamble_groups::record(&layout, &mut plan);
    }
    plan.render(source, protected, ending, local_newlines)
        .resolve_priorities()
        .apply_borrowing_recorded(source, history)
}

// The width of a stack includes its enclosing formula and the indentation
// already applied to the physical line. Measure it after both are settled.
pub(super) fn break_substacks<'s>(
    source: &'s str,
    kind: FileKind,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<Cow<'s, str>, FormatError> {
    let parsed = parsing.snapshot(source, true, true)?;
    let analysis = parsed.analysis(&config.config);
    let displays = crate::code_layout::merged(
        parsed
            .blocks
            .as_deref()
            .expect("stack blocks")
            .iter()
            .filter(|block| crate::packages::math::is_display_block(block))
            .filter(|block| {
                !analysis
                    .declared_environments()
                    .contains(block.name.as_str())
            })
            .map(|block| block.body.clone())
            .collect(),
    );
    let tokens = parsed.tokens.as_deref().expect("stack tokens");
    let excluded =
        crate::math_layout::stack_exclusions(source, tokens, &displays, analysis.model(), config);
    let mut plan = Boundaries::default();
    for (i, token) in tokens.iter().enumerate() {
        if token.kind != syntax::TokenKind::Command {
            continue;
        }
        let name = &source[token.span.start + 1..token.span.end];
        if !matches!(name, "substack" | "crampedsubstack") {
            continue;
        }
        let context = analysis.model().invocation_context_at(token.span.start);
        if !(context.has_package("mathtools")
            || name == "substack" && context.has_package("amsmath"))
            || name == "substack"
                && (!syntax::is_protected(token.span.start, &displays)
                    || syntax::is_protected(token.span.start, &excluded))
            || analysis.declared_commands().contains(name)
            || config.config.syntax.commands.contains_key(name)
            || config.config.breaks.rules.contains_key(name)
        {
            continue;
        }
        if let Some(breaks) =
            crate::packages::math::substack_breaks(source, token, &tokens[i + 1..], config)
        {
            for pos in breaks {
                let before = source.as_bytes()[pos] == b'}';
                plan.record(pos, BreakMode::Line, before, EditOrigin::Layout);
            }
        }
    }
    render_late_breaks(source, kind, config, parsing, plan)
}

pub(super) fn recheck_tikz_paths<'s>(
    source: &'s str,
    kind: FileKind,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<Cow<'s, str>, FormatError> {
    let parsed = parsing.snapshot(source, true, true)?;
    let blocks = parsed.blocks.as_deref().expect("TikZ blocks");
    let mut plan = Boundaries::default();
    for (pos, mode, before) in
        crate::tikz::boundaries(source, blocks, config, &parsed.protected, true)
    {
        plan.record(pos, mode, before, EditOrigin::TikzPath);
    }
    render_late_breaks(source, kind, config, parsing, plan)
}

fn render_late_breaks<'s>(
    source: &'s str,
    kind: FileKind,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
    plan: Boundaries<'s>,
) -> Result<Cow<'s, str>, FormatError> {
    let parsed = parsing.snapshot(source, true, true)?;
    let local_newlines = (config.config.output.line_ending == LineEnding::Preserve
        && source.contains("\r\n"))
    .then(|| parsed.document.newlines());
    let edited = plan
        .render(
            source,
            &parsed.protected,
            super::preferred_ending(source, config),
            local_newlines,
        )
        .resolve_priorities()
        .apply_borrowing_recorded(source, None)?;
    match edited {
        Cow::Borrowed(_) => Ok(edited),
        Cow::Owned(text) => {
            super::indent_after_arguments(&text, config, kind, parsing, &[]).map(Cow::Owned)
        }
    }
}

fn has_adjacent_declaration_candidates(source: &str) -> bool {
    source.matches(r"\new").nth(1).is_some()
        || source.contains(r"\makeglossary")
        || source
            .as_bytes()
            .windows(2)
            .any(|pair| matches!(pair, b"}\\" | b"]\\"))
        || source
            .lines()
            .any(|line| line.matches('\\').nth(1).is_some() && line.contains(['}', ']']))
}

// Signatures include trailing optional operands so a following command can only
// begin a new record after the whole declaration has been consumed.
fn preamble_signature(name: &str) -> Option<&'static str> {
    Some(match name {
        "documentclass" | "usepackage" | "RequirePackage" | "setmainfont" | "setsansfont"
        | "setmonofont" | "setCJKmainfont" => "omo",
        "PassOptionsToPackage"
        | "PassOptionsToClass"
        | "setlength"
        | "addtolength"
        | "titleformat*"
        | "lstdefinestyle"
        | "newglossaryentry" => "mm",
        "newcommand" | "renewcommand" | "providecommand" | "DeclareRobustCommand" => "smoom",
        "newenvironment" | "renewenvironment" => "smoomm",
        "NewDocumentCommand"
        | "RenewDocumentCommand"
        | "ProvideDocumentCommand"
        | "DeclareDocumentCommand"
        | "DeclareFontFamily"
        | "DeclarePairedDelimiter"
        | "newlist"
        | "crefname"
        | "Crefname" => "mmm",
        "NewDocumentEnvironment"
        | "RenewDocumentEnvironment"
        | "ProvideDocumentEnvironment"
        | "DeclareDocumentEnvironment"
        | "DeclareMathSymbol" => "mmmm",
        "newcounter" => "mo",
        "counterwithin" | "DeclareFieldFormat" | "DeclareNameAlias" => "somm",
        "newlength"
        | "newsavebox"
        | "theoremstyle"
        | "geometry"
        | "pagestyle"
        | "title"
        | "author"
        | "date"
        | "graphicspath"
        | "DeclareGraphicsExtensions"
        | "usetikzlibrary"
        | "tikzset"
        | "pgfplotsset"
        | "lstset"
        | "sisetup"
        | "hypersetup"
        | "AtBeginDocument"
        | "AtEndDocument"
        | "DeclareBibliographyCategory" => "m",
        "newtheoremstyle" => "mmmmmmmmm",
        "DeclareMathDelimiter" | "DeclareFontShape" => "mmmmmm",
        "DeclareMathAlphabet" => "mmmmm",
        "definecolor" | "providecolor" | "newacronym" => "ommm",
        "colorlet" => "omom",
        "fancyhead" | "fancyfoot" | "captionsetup" | "setdefaultlanguage" | "setotherlanguage"
        | "addbibresource" => "om",
        "titleformat" => "mommmmo",
        "titlespacing" => "smmmmo",
        "setlist" => "som",
        "newcolumntype" | "AddToHook" => "mom",
        "DeclareSIUnit" => "omm",
        "makeindex" => "o",
        _ => return None,
    })
}

fn braced_record_end(source: &str, cursor: usize, count: usize) -> Option<usize> {
    (0..count).try_fold(cursor, |end, _| {
        syntax::balanced_end(source, crate::trivia::skip(source, end), b'{', b'}')
    })
}

fn package_record_end<'a>(
    line: &'a str,
    name: &str,
    cursor: usize,
    colors: bool,
    series: &mut Option<&'a str>,
) -> Option<usize> {
    let signature = match (colors, name, *series) {
        (false, "DeclareInputText" | "DeclareInputMath", _) => "mm",
        (true, "definecolorseries", None) => "mmmomom",
        (true, "resetcolorseries", Some(_)) => "om",
        (true, "definecolor", None) => "ommm",
        _ => return None,
    };
    let finish = syntax::arguments::braced_reader_end(line, cursor, signature)?;
    let args = &line[cursor..finish];
    let key = args.split_once('{')?.1.split_once('}')?.0;
    if !colors {
        return (key.bytes().all(|b| b.is_ascii_digit()) && key.parse::<u8>().is_ok())
            .then_some(finish);
    }
    if key.is_empty() || key.contains('{') || args.contains('\\') {
        return None;
    }
    match name {
        "definecolorseries" => *series = Some(key),
        "resetcolorseries" if *series == Some(key) => *series = None,
        "resetcolorseries" => return None,
        _ => {}
    }
    Some(finish)
}

fn static_graphics_rule(arguments: &str) -> bool {
    let mut rest = arguments;
    for index in 0..3 {
        let Some((value, tail)) = rest
            .trim_start()
            .strip_prefix('{')
            .and_then(|s| s.split_once('}'))
        else {
            return false;
        };
        if (index < 2 && value.is_empty())
            || !value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-*".contains(&b))
        {
            return false;
        }
        rest = tail;
    }
    rest.trim_start() == "{}"
}

#[derive(Default)]
struct DeclarationHistory<'s> {
    paired_declaration: Option<(&'s str, usize)>,
    anchor_end: Option<usize>,
    toggle: Option<(&'s str, usize)>,
    boolean: Option<(&'s str, usize)>,
    swapnumbers_end: Option<usize>,
    makeindex_end: Option<usize>,
    previous_record: Option<(&'static str, usize)>,
    appendix_end: Option<usize>,
    previous_newif: Option<usize>,
    previous_register: Option<usize>,
    previous: Option<usize>,
}
struct Declaration<'s, 'c> {
    source: &'s str,
    name: &'s str,
    at: usize,
    end: usize,
    preamble: bool,
    kind: FileKind,
    class: Option<&'c str>,
    beamer_breaks: bool,
    context: crate::packages::context::InvocationContext<'c>,
}
impl BreakLayout<'_, '_> {
    fn standard_float_or_keywords(&self, block: &Block) -> bool {
        let name = block.name.as_str();
        let analysis = self.index.analysis;
        let model = analysis.model();
        let at = block.begin.start;
        let syntax = &self.index.config.config.syntax;
        let known = match name {
            "sidewaystable" | "sidewaystable*" | "sidewaysfigure" | "sidewaysfigure*" => {
                model.invocation_context_at(at).has_package("rotating")
            }
            "keywords" => {
                let argument = self.source[block.body.clone()].trim_ascii();
                matches!(
                    model.document_class(),
                    Some("revtex4" | "revtex4-1" | "revtex4-2")
                ) && syntax::balanced_end(argument, 0, b'{', b'}') == Some(argument.len())
            }
            _ => return false,
        };
        known
            && !analysis.declared_environments().contains(name)
            && !syntax.environment_arguments.contains_key(name)
            && !analysis.declared_commands().contains(name)
            && !analysis.declared_commands().contains(&format!("end{name}"))
            && !syntax.commands.contains_key(name)
            && !syntax.commands.contains_key(&format!("end{name}"))
            && syntax::command_at(self.source, at).is_some_and(|(command, _)| command == "begin")
            && !syntax::is_protected(at, model.stored_argument_ranges())
    }

    fn page_commands(&self, first: &Declaration<'_, '_>, plan: &mut Boundaries<'_>) {
        let source = self.source;
        let mut cursor = first.at;
        if !matches!(
            first.name,
            "clearpage"
                | "cleardoublepage"
                | "pagenumbering"
                | "begingroup"
                | "pagestyle"
                | "thispagestyle"
                | "tableofcontents"
                | "listoffigures"
                | "listoftables"
        ) || first.context.environment() != Some("document")
            || !source[syntax::line_start(source, cursor)..cursor]
                .trim()
                .is_empty()
            || !matches!(
                first.class,
                Some("article" | "report" | "book" | "ctexart" | "ctexrep" | "ctexbook")
            )
        {
            return;
        }
        let line = source[..syntax::line_end(source, cursor)].trim_end_matches(['\r', '\n']);
        let mut boundaries = Vec::new();
        let mut depth = 0usize;
        let settings = &self.index.config.config;
        let declared = self.index.analysis.declared_commands();
        if self
            .index
            .analysis
            .declared_environments()
            .contains("document")
            || settings
                .syntax
                .environment_arguments
                .contains_key("document")
        {
            return;
        }
        while cursor < line.len() && !line[cursor..].starts_with('%') {
            let Some((name, end)) = syntax::command_at(line, cursor) else {
                return;
            };
            if declared.contains(name)
                || settings.syntax.commands.contains_key(name)
                || settings.breaks.rules.contains_key(name)
                || settings
                    .protect
                    .commands
                    .iter()
                    .any(|command| command == name)
                || syntax::is_protected(cursor, self.protected)
            {
                return;
            }
            let count = match name {
                "clearpage" | "cleardoublepage" | "tableofcontents" | "listoffigures"
                | "listoftables" => 0,
                "begingroup" => {
                    depth += 1;
                    0
                }
                "endgroup" if depth > 0 => {
                    depth -= 1;
                    0
                }
                "pagenumbering" | "pagestyle" | "thispagestyle" => 1,
                "setcounter" if line[end..].trim_start().starts_with("{page}") => 2,
                _ => return,
            };
            let Some(finish) = braced_record_end(line, end, count) else {
                return;
            };
            if cursor != first.at {
                boundaries.push(cursor);
            }
            cursor = line.len() - line[finish..].trim_start_matches([' ', '\t']).len();
        }
        if depth == 0 {
            for position in boundaries {
                plan.record(position, BreakMode::Line, true, EditOrigin::Layout);
            }
        }
    }

    fn package_declarations(&self, first: &Declaration<'_, '_>, plan: &mut Boundaries<'_>) {
        let package = match first.name {
            "definecolorseries" => "xcolor",
            "DeclareInputText" | "DeclareInputMath" => "inputenc",
            "floatstyle" => "float",
            _ => return,
        };
        if !first.context.has_package(package) {
            return;
        }
        let config = &self.index.config.config;
        let prefix = self.source[..first.at].trim_end_matches([' ', '\t']);
        if !prefix.is_empty() && !prefix.ends_with('\n') {
            return;
        }
        let start = prefix.len();
        let end = syntax::line_end(self.source, first.at);
        let line = &self.source[start..end];
        if line.contains(['%', '#', '^'])
            || config.breaks.categories.contains_key("command")
            || package != "float"
                && crate::wrap::display_width(line.trim_end(), 0, config.indent.width.max(1))
                    <= config.layout.columns
        {
            return;
        }
        let mut pos = first.at - start;
        let mut series = None;
        let mut awaiting_float = false;
        let mut breaks = Vec::new();
        // Validate the entire line before scheduling any breaks in the group.
        while pos < line.len() {
            let Some((name, cursor)) = syntax::command_at(line, pos) else {
                return;
            };
            if self.index.analysis.declared_commands().contains(name)
                || config.syntax.commands.contains_key(name)
                || config.arguments.rules.contains_key(name)
                || config.breaks.rules.contains_key(name)
                || config.protect.commands.iter().any(|cmd| cmd == name)
                || syntax::is_protected(start + pos, self.protected)
            {
                return;
            }
            let finish = if package == "float" {
                let signature = match (awaiting_float, name) {
                    (false, "floatstyle") | (true, "restylefloat") => "m",
                    (true, "newfloat") => "mmmo",
                    _ => return,
                };
                awaiting_float = !awaiting_float;
                syntax::arguments::braced_reader_end(line, cursor, signature)
            } else {
                package_record_end(line, name, cursor, package == "xcolor", &mut series)
            };
            let Some(finish) = finish else {
                return;
            };
            if start + pos != first.at {
                breaks.push(start + pos);
            }
            pos = crate::trivia::skip(line, finish);
        }
        if series.is_none() && !awaiting_float {
            for at in breaks {
                plan.record(at, BreakMode::Line, true, EditOrigin::Layout);
            }
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Declaration break rules share a single ordered edit plan."
    )]
    fn declaration_lines(&self, kind: FileKind, plan: &mut Boundaries<'_>) {
        let source = self.source;
        let config = &self.index.config.config;
        let declared = self.index.analysis.declared_commands();
        let preamble_end = self
            .blocks
            .iter()
            .find(|block| block.kind == BlockKind::Environment && block.name == "document")
            .map_or(source.len(), |block| block.begin.start);
        let pictures: Vec<_> = self
            .blocks
            .iter()
            .filter(|b| {
                b.kind == BlockKind::Environment
                    && b.name == "picture"
                    && source[b.body.clone()].trim_start().starts_with('(')
            })
            .filter_map(|b| {
                let start = syntax::arguments::signature_end(source, b.body.start, "pp")?;
                Some(start..b.body.end)
            })
            .collect();
        let mut history = DeclarationHistory::default();
        let mut depth = 0usize;
        for token in self.tokens {
            match token.kind {
                syntax::TokenKind::OpenBrace => depth += 1,
                syntax::TokenKind::CloseBrace => depth = depth.saturating_sub(1),
                syntax::TokenKind::Command if depth == 0 => (),
                _ => continue,
            }
            if token.kind != syntax::TokenKind::Command {
                continue;
            }
            let at = token.span.start;
            let Some((name, end)) = syntax::command_at(source, at) else {
                continue;
            };
            let base = name.trim_end_matches('*');
            if base == "pgfdeclarelayer" && !config.tikz.enabled
                || declared.contains(base)
                || config.syntax.commands.contains_key(base)
                || config.breaks.rules.contains_key(base)
                || base == "DeclareGraphicsRule"
                    && (config.breaks.categories.contains_key("command")
                        || config
                            .protect
                            .commands
                            .iter()
                            .any(|command| command == base))
                || syntax::is_protected(at, self.protected)
            {
                continue;
            }
            let context = self.index.analysis.model().invocation_context_at(at);
            let command = Declaration {
                source,
                name,
                at,
                end,
                preamble: at < preamble_end,
                kind,
                class: self.index.analysis.model().document_class(),
                beamer_breaks: self.index.config.config.beamer.breaks_for(name),
                context,
            };
            if command.preamble && context.environment().is_none() {
                self.package_declarations(&command, plan);
            }
            self.page_commands(&command, plan);
            command.paired_commands(&mut history, plan);
            if name == "appendix"
                && context.environment() == Some("document")
                && command.class == Some("book")
            {
                history.appendix_end = Some(end);
            }
            if command.ends_record_group(&mut history, plan) {
                continue;
            }
            if let Some((family, finish)) = command.record() {
                if context.environment().is_some_and(|env| {
                    self.index.analysis.declared_environments().contains(env)
                        || config.syntax.environment_arguments.contains_key(env)
                }) {
                    continue;
                }
                if history.previous_record.is_some_and(|(prior, last)| {
                    prior == family
                        && (command.spaced_before(last)
                            || family == "algorithm inputs" && at == last)
                }) {
                    plan.record(at, BreakMode::Line, true, EditOrigin::Layout);
                }
                history.previous_record = Some((family, finish));
                continue;
            }
            if command.register(&mut history, plan)
                || command.environment_breaks(self.index.analysis.declared_environments(), plan)
            {
                continue;
            }
            command.general(
                &pictures,
                self.index.analysis.declared_environments(),
                &mut history.previous,
                plan,
            );
        }
    }
}
impl<'s> Declaration<'s, '_> {
    fn spaced_before(&self, last: usize) -> bool {
        last < self.at
            && self.source[last..self.at]
                .bytes()
                .all(|b| matches!(b, b' ' | b'\t'))
    }
    fn paired_declarations(&self, history: &mut DeclarationHistory<'s>, plan: &mut Boundaries<'_>) {
        if !self.preamble || self.context.environment().is_some() {
            return;
        }
        let Self {
            source,
            name,
            at,
            end,
            ..
        } = *self;
        let arity = match name {
            "DeclareGraphicsRule"
                if self.context.has_package("graphicx") || self.context.has_package("graphics") =>
            {
                4
            }
            "numberwithin" if self.context.has_package("amsmath") => 2,
            "lstalias" if self.context.has_package("listings") => 2,
            "floatname" if self.context.has_package("float") => 2,
            "cftsetindents" if self.context.has_package("tocloft") => 3,
            "nomenclature" if self.context.has_package("nomencl") => 2,
            "pgfdeclarelayer"
                if self.context.has_package("pgf") || self.context.has_package("tikz") =>
            {
                1
            }
            _ => return,
        };
        let line_start = syntax::line_start(source, at);
        let line_end = syntax::line_end(source, at);
        let adjacent = history.paired_declaration.is_some_and(|(previous, last)| {
            previous == name
                && last <= at
                && source[last..at].bytes().all(|b| matches!(b, b' ' | b'\t'))
        });
        if (adjacent || source[line_start..at].trim().is_empty())
            && (!matches!(name, "numberwithin" | "DeclareGraphicsRule")
                || !source[at..line_end].contains('%'))
            && let Some(finish) = braced_record_end(&source[..line_end], end, arity)
            && (name != "DeclareGraphicsRule" || static_graphics_rule(&source[end..finish]))
            && (name != "pgfdeclarelayer" || {
                let layer = &source[crate::trivia::skip(source, end) + 1..finish - 1];
                !layer.is_empty()
                    && layer
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            })
        {
            if adjacent {
                plan.record(at, BreakMode::Line, true, EditOrigin::Layout);
            }
            history.paired_declaration = Some((name, finish));
        }
    }

    fn paired_commands(&self, history: &mut DeclarationHistory<'s>, plan: &mut Boundaries<'_>) {
        let Self {
            source,
            name,
            at,
            end,
            ..
        } = *self;
        let environment = self.context.environment();
        self.paired_declarations(history, plan);
        if self.preamble
            && environment.is_none()
            && matches!(name, "makeindex" | "makeglossary")
            && ![
                "imakeidx",
                "indextools",
                "splitidx",
                "index",
                "glossary",
                "glossaries",
            ]
            .iter()
            .any(|pkg| self.context.possibly_has_package(pkg))
        {
            if name == "makeindex" && source[syntax::line_start(source, at)..at].trim().is_empty() {
                history.makeindex_end = Some(end);
            } else if name == "makeglossary"
                && history
                    .makeindex_end
                    .is_some_and(|last| last == at || self.spaced_before(last))
            {
                let tail = source[end..syntax::line_end(source, end)].trim();
                if tail.is_empty() || tail.starts_with('%') {
                    plan.record(at, BreakMode::Line, true, EditOrigin::Layout);
                }
            }
        }
        if self.preamble && environment.is_none() && self.context.has_package("amsthm") {
            match name {
                "swapnumbers" if source[syntax::line_start(source, at)..at].trim().is_empty() => {
                    history.swapnumbers_end = Some(end);
                }
                "theoremstyle"
                    if history
                        .swapnumbers_end
                        .is_some_and(|last| last == at || self.spaced_before(last))
                        && braced_record_end(source, end, 1).is_some() =>
                {
                    plan.record(at, BreakMode::Line, true, EditOrigin::Layout);
                }
                _ => (),
            }
        }
        if environment == Some("document")
            && name == "phantomsection"
            && self.context.has_package("hyperref")
        {
            history.anchor_end = Some(end);
        }
        if name == "addcontentsline"
            && history
                .anchor_end
                .is_some_and(|last| self.spaced_before(last))
            && braced_record_end(source, end, 3).is_some()
        {
            plan.record(at, BreakMode::Line, true, EditOrigin::Layout);
        }
        self.paired_toggle(history, plan);
    }

    fn paired_toggle(&self, history: &mut DeclarationHistory<'s>, plan: &mut Boundaries<'_>) {
        let Self {
            source,
            name,
            at,
            end,
            ..
        } = *self;
        if self.context.environment().is_none()
            && self.preamble
            && matches!(
                name,
                "newtoggle" | "toggletrue" | "togglefalse" | "newbool" | "booltrue" | "boolfalse"
            )
            && self.context.has_package("etoolbox")
        {
            let start = crate::trivia::skip(source, end);
            if let Some(finish) = syntax::balanced_end(source, start, b'{', b'}') {
                let key = &source[start + 1..finish - 1];
                if !key.is_empty()
                    && key.bytes().all(|b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'-' | b':' | b'_' | b'@')
                    })
                {
                    let boolean = matches!(name, "newbool" | "booltrue" | "boolfalse");
                    let previous = if boolean {
                        &mut history.boolean
                    } else {
                        &mut history.toggle
                    };
                    if matches!(name, "newtoggle" | "newbool") {
                        *previous = Some((key, finish));
                    } else if previous.is_some_and(|(prev, last)| {
                        prev == key && (self.spaced_before(last) || at == last)
                    }) {
                        plan.record(at, BreakMode::Line, true, EditOrigin::Layout);
                    }
                }
            }
        }
    }
    fn ends_record_group(
        &self,
        history: &mut DeclarationHistory<'_>,
        plan: &mut Boundaries<'_>,
    ) -> bool {
        let Self {
            source,
            name,
            at,
            end,
            kind,
            ..
        } = *self;
        let environment = self.context.environment();
        match (environment, name) {
            (Some("document"), "chapter" | "chapter*")
                if self.class == Some("book")
                    && history
                        .appendix_end
                        .is_some_and(|last| self.spaced_before(last)) =>
            {
                if syntax::arguments::signature_end(source, end, "o")
                    .and_then(|pos| braced_record_end(source, pos, 1))
                    .is_some()
                {
                    plan.record(at, BreakMode::Line, true, EditOrigin::Layout);
                }
                history.previous_record = None;
                true
            }
            (None, "ProcessOptions" | "ProcessOptions*")
                if kind == FileKind::Style && self.preamble =>
            {
                if history.previous_record.is_some_and(|(family, finish)| {
                    family == "option defaults" && self.spaced_before(finish)
                }) {
                    plan.record(at, BreakMode::Line, true, EditOrigin::Layout);
                }
                history.previous_record = None;
                true
            }
            _ => false,
        }
    }
    fn record(&self) -> Option<(&'static str, usize)> {
        let Self {
            source, name, end, ..
        } = *self;
        let environment = self.context.environment();
        if environment.is_none() && self.preamble {
            return self.preamble_record();
        }
        match (environment, name) {
            (Some("document"), "frontmatter" | "mainmatter" | "backmatter" | "appendix")
                if self.class == Some("book") =>
            {
                Some(("book divisions", end))
            }
            (Some("document"), "clearpage" | "cleardoublepage") => Some(("page setup", end)),
            (Some("document"), "pagenumbering" | "pagestyle" | "thispagestyle") => {
                braced_record_end(source, end, 1).map(|pos| ("page setup", pos))
            }
            (Some("document"), "tableofcontents" | "listoffigures" | "listoftables")
                if matches!(self.class, Some("article" | "report" | "book"))
                    && !source[crate::trivia::skip(source, end)..].starts_with('[') =>
            {
                Some((
                    if self.class == Some("book") {
                        "book divisions"
                    } else {
                        "contents lists"
                    },
                    end,
                ))
            }
            (Some("document"), "bibliographystyle" | "bibliography")
                if !self.context.possibly_has_package("multibbl")
                    && !self.context.possibly_has_package("biblatex") =>
            {
                syntax::balanced_end(source, crate::trivia::skip(source, end), b'{', b'}')
                    .map(|finish| ("bibtex", finish))
            }
            (Some("frame"), "frametitle" | "framesubtitle") => {
                let mut arg = crate::trivia::skip(source, end);
                for (open, close) in [(b'<', b'>'), (b'[', b']')] {
                    if source.as_bytes().get(arg) == Some(&open) {
                        let Some(finish) = syntax::balanced_end(source, arg, open, close) else {
                            break;
                        };
                        arg = crate::trivia::skip(source, finish);
                    }
                }
                syntax::balanced_end(source, arg, b'{', b'}').map(|finish| ("frame", finish))
            }
            (Some("letter"), "cc" | "encl") if self.class == Some("letter") => {
                syntax::balanced_end(source, crate::trivia::skip(source, end), b'{', b'}')
                    .map(|finish| ("letter", finish))
            }
            _ => None,
        }
    }
    fn preamble_record(&self) -> Option<(&'static str, usize)> {
        let Self {
            source,
            name,
            end,
            kind,
            ..
        } = *self;
        match name {
            "NeedsTeXFormat" | "ProvidesPackage" | "ExecuteOptions" if kind == FileKind::Style => {
                braced_record_end(source, end, 1).and_then(|pos| {
                    if name == "ExecuteOptions" {
                        Some(("option defaults", pos))
                    } else {
                        syntax::arguments::signature_end(source, pos, "o")
                            .map(|finish| ("package header", finish))
                    }
                })
            }
            "SetKwInput" if self.context.has_package("algorithm2e") => {
                braced_record_end(source, end, 2).map(|finish| ("algorithm inputs", finish))
            }
            "DeclareMathSizes" => {
                braced_record_end(source, end, 4).map(|finish| ("math sizes", finish))
            }

            "AtBeginSection"
            | "AtBeginSubsection"
            | "AtBeginSubsubsection"
            | "usetheme"
            | "usecolortheme"
            | "usefonttheme"
            | "useinnertheme"
            | "useoutertheme"
                if self.class == Some("beamer") && self.beamer_breaks =>
            {
                let family = if name.starts_with("use") {
                    "beamer themes"
                } else {
                    "beamer section hooks"
                };
                syntax::arguments::signature_end(source, end, "o")
                    .and_then(|pos| {
                        syntax::balanced_end(source, crate::trivia::skip(source, pos), b'{', b'}')
                    })
                    .map(|finish| (family, finish))
            }
            "setcounter" | "addtocounter" | "DeclareUnicodeCharacter" => {
                let start = crate::trivia::skip(source, end);
                syntax::balanced_end(source, start, b'{', b'}').and_then(|first| {
                    let family = if name == "DeclareUnicodeCharacter" {
                        let digits = &source[start + 1..first - 1];
                        if !digits.bytes().all(|b| b.is_ascii_hexdigit())
                            || u32::from_str_radix(digits, 16)
                                .ok()
                                .and_then(char::from_u32)
                                .is_none()
                        {
                            return None;
                        }
                        "Unicode mappings"
                    } else {
                        "counter settings"
                    };
                    syntax::balanced_end(source, crate::trivia::skip(source, first), b'{', b'}')
                        .map(|finish| (family, finish))
                })
            }
            "DeclareOption" | "DeclareOption*"
                if matches!(kind, FileKind::Style | FileKind::Class) =>
            {
                crate::packages::commands::command_data_ranges(source, name, end)
                    .and_then(|ranges| ranges.last().map(|body| ("DeclareOption", body.end + 1)))
            }
            _ => None,
        }
    }
    fn register(&self, history: &mut DeclarationHistory<'_>, plan: &mut Boundaries<'_>) -> bool {
        let Self {
            source,
            name,
            at,
            end,
            ..
        } = *self;
        let environment = self.context.environment();
        if matches!(name, "newif" | "newcount" | "newdimen" | "newskip")
            && self.preamble
            && environment.is_none()
        {
            let operand =
                end + source[end..].len() - source[end..].trim_start_matches([' ', '\t']).len();
            let previous = if name == "newif" {
                &mut history.previous_newif
            } else {
                &mut history.previous_register
            };
            if let Some((control, finish)) = syntax::command_at(source, operand)
                && control.bytes().all(|byte| byte.is_ascii_alphabetic())
                && control != "csname"
                && (name != "newif" || control.starts_with("if") && control.len() > 2)
            {
                let adjacent = previous.is_some_and(|last: usize| {
                    last < at && source[last..at].bytes().all(|b| matches!(b, b' ' | b'\t'))
                });
                if adjacent {
                    plan.record(at, BreakMode::Line, true, EditOrigin::Layout);
                }
                if adjacent
                    || source[..at]
                        .rsplit('\n')
                        .next()
                        .is_some_and(|prefix| prefix.trim().is_empty())
                {
                    *previous = Some(finish);
                }
            }
            return true;
        }
        false
    }
    fn environment_breaks(&self, declared: &HashSet<String>, plan: &mut Boundaries<'_>) -> bool {
        let Self {
            source,
            name,
            at,
            end,
            ..
        } = *self;
        let base = name.trim_end_matches('*');
        let environment = self.context.environment();
        if base == "switchcolumn"
            && environment == Some("paracol")
            && !declared.contains("paracol")
            && at > 0
            && source.as_bytes()[at - 1].is_ascii_whitespace()
        {
            let next = crate::trivia::skip(source, end);
            if name.ends_with('*') && source.as_bytes().get(next) == Some(&b'[') {
                return true;
            }
            let end = if source.as_bytes().get(next) == Some(&b'[') {
                let Some(end) = syntax::balanced_end(source, next, b'[', b']') else {
                    return true;
                };
                end
            } else {
                end
            };
            let star = crate::trivia::skip(source, end);
            let end = if source.as_bytes().get(star) == Some(&b'*') && !name.ends_with('*') {
                let after = star + 1;
                if source[crate::trivia::skip(source, after)..].starts_with('[') {
                    return true;
                }
                after
            } else {
                end
            };
            if source
                .as_bytes()
                .get(end)
                .is_some_and(u8::is_ascii_whitespace)
                && !source[crate::trivia::skip(source, end)..].starts_with('*')
            {
                plan.record(at, BreakMode::Line, true, EditOrigin::Layout);
                plan.record(end, BreakMode::Line, false, EditOrigin::Layout);
            }
            return true;
        }
        if name == "bibitem"
            && environment == Some("thebibliography")
            && !declared.contains("thebibliography")
        {
            if syntax::arguments::signature_end(source, end, "om").is_some()
                && !source[..at]
                    .rsplit('\n')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .is_empty()
            {
                plan.record(at, BreakMode::Line, true, EditOrigin::Layout);
            }
            return true;
        }
        false
    }
    fn general(
        &self,
        pictures: &[Range<usize>],
        declared: &HashSet<String>,
        previous: &mut Option<usize>,
        plan: &mut Boundaries<'_>,
    ) {
        let Self {
            source,
            name,
            at,
            end,
            ..
        } = *self;
        let base = name.trim_end_matches('*');
        let environment = self.context.environment();
        let signature = match base {
            "SetKwInOut" if name == base => Some("mm"),
            "newtheorem" if source[crate::trivia::skip(source, end)..].starts_with('*') => {
                Some("smm")
            }
            "put"
                if environment == Some("picture")
                    && pictures.iter().any(|body| body.contains(&at))
                    && !declared.contains("picture") =>
            {
                Some("r()m")
            }
            "DeclareMathOperator" | "newtheorem" => {
                crate::packages::commands::declaration_signature(source, name, end)
            }
            _ if self.preamble => preamble_signature(name).or_else(|| preamble_signature(base)),
            _ => None,
        };
        let signature = if base == "lstdefinelanguage" && self.preamble {
            let first = syntax::arguments::signature_end(source, end, "om");
            Some(
                if first
                    .is_some_and(|pos| source[crate::trivia::skip(source, pos)..].starts_with('['))
                {
                    "omommo"
                } else {
                    "ommo"
                },
            )
        } else {
            signature
        };
        let Some(finish) =
            signature.and_then(|sig| syntax::arguments::signature_end(source, end, sig))
        else {
            return;
        };
        let adjacent = previous.is_some_and(|last: usize| {
            last <= at && source[last..at].bytes().all(|c| matches!(c, b' ' | b'\t'))
        });
        if adjacent {
            plan.record(at, BreakMode::Line, true, EditOrigin::Layout);
        }
        if adjacent
            || source[..at]
                .rsplit('\n')
                .next()
                .unwrap_or("")
                .trim()
                .is_empty()
            || base == "put"
                && pictures
                    .iter()
                    .any(|body| body.contains(&at) && source[body.start..at].trim().is_empty())
        {
            *previous = Some(finish);
        }
    }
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
    standard_theorem: bool,
}

impl BreakLayout<'_, '_> {
    fn standard_theorem(&self, block: &Block) -> bool {
        let name = block.name.as_str();
        let analysis = self.index.analysis;
        let model = analysis.model();
        let at = block.begin.start;
        let theorem = model.standard_theorem_at(at);
        if !theorem && name != "proof" {
            return false;
        }
        let settings = &self.index.config.config.syntax;
        let context = model.invocation_context_at(at);
        let commands = analysis.declared_commands();
        (theorem
            || context.has_package("amsthm")
            || matches!(
                model.document_class(),
                Some("amsart" | "amsbook" | "amsproc")
            ))
            && !["ntheorem", "theorem", "thmtools", "thmbox"]
                .iter()
                .any(|package| context.possibly_has_package(package))
            && (theorem || !analysis.declared_environments().contains(name))
            && !commands.contains(name)
            && !commands.contains(&format!("end{name}"))
            && !commands.contains("newtheorem")
            && !settings.commands.contains_key(name)
            && !settings.commands.contains_key("newtheorem")
            && (!settings.environment_arguments.contains_key(name)
                || settings.inferred_environment_arguments.contains_key(name))
            && (syntax::command_at(self.source, at).is_some_and(|(command, _)| command == "begin")
                || theorem
                    && model
                        .boundary_at(at)
                        .is_some_and(|alias| alias.begin && alias.environment == name))
            && !syntax::is_protected(at, model.stored_argument_ranges())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Block-specific rules contribute to one ordered set of line boundaries."
    )]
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
            let standard_theorem = block.kind == BlockKind::Environment
                && !explicit_rule
                && self.standard_theorem(block);
            let preserve_adjacency = !explicit_rule
                && (block.kind == BlockKind::Loop
                    && !self.foreach_path_breaks.contains(&block.body.start)
                    || block.kind == BlockKind::Environment
                        && !standard_theorem
                        && !self.standard_float_or_keywords(block)
                        && (super::source_environment_signature(
                            &block.name,
                            analysis,
                            block.begin.end,
                        )
                        .is_none()
                            || crate::packages::environments::preserves_tight_whitespace(
                                &block.name,
                            )
                            || declared_environments.contains(block.name.as_str())));
            let policy = BlockRule {
                rule,
                origin,
                split_outer,
                preserve_adjacency,
                standard_theorem,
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
        let Some(body_start) = self.body_start(block_index, block, policy, plan) else {
            return;
        };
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
        plan: &mut Boundaries<'_>,
    ) -> Option<usize> {
        let source = self.source;
        let rule = policy.rule;
        let config = self.index.config;
        let analysis = self.index.analysis;
        let protected = self.protected;
        if block.kind == BlockKind::Environment {
            let header = self.index.header(block_index);
            let name = block.name.as_str();
            if policy.origin.priority() != 0 || rule.body != BreakMode::Line {
                return Some(header);
            }
            let signature = super::environment_signature(name);
            let variable = !policy.standard_theorem
                && (name != "keywords" || policy.preserve_adjacency)
                && (signature.is_none() || crate::packages::classes::preserves_opening_line(name));
            let settings = &config.config.syntax;
            let configured = settings.environment_arguments.contains_key(name)
                && !settings.inferred_environment_arguments.contains_key(name);
            let infer = variable
                && !configured
                && analysis.box_arguments_at(name, block.body.start).is_none();
            if variable
                && !infer
                && !configured
                && header > block.body.start
                && header < block.body.end
                && source[header..block.body.end].starts_with('[')
                && let Some(end) =
                    syntax::balanced_end(&source[..block.body.end], header, b'[', b']')
                && let Some(label) = opening_line::label_end(&source[..block.body.end], end)
                && !syntax::overlaps(&(header..label), protected)
                && !source[header..label].contains(['\n', '\r', '%'])
                && source[label..block.body.end]
                    .trim_start_matches([' ', '\t'])
                    .starts_with(['\n', '\r'])
            {
                return Some(label);
            }
            if (policy.standard_theorem || variable && !infer) && header > block.body.start {
                let mode = if policy.standard_theorem {
                    BreakMode::Line
                } else {
                    BreakMode::CommentLine
                };
                opening_line::wrap_arguments(
                    source,
                    block,
                    header,
                    &config.config,
                    protected,
                    |at| plan.record(at, mode, true, policy.origin),
                );
            }
            if let Some(end) = opening_line::label_end(&source[..block.body.end], header)
                && !syntax::overlaps(&(header..end), protected)
            {
                return Some(end);
            }
            if variable {
                if infer
                    && header == block.body.start
                    && !analysis.declared_environments().contains(name)
                    && matches!(signature, None | Some("o"))
                    && let Some(end) = opening_line::inline_groups(
                        source,
                        block.body.clone(),
                        protected,
                        signature.is_some(),
                    )
                {
                    let next = crate::trivia::skip_until(source, end, block.body.end);
                    return syntax::env_at(source, next)
                        .is_some_and(|(_, begin, _)| begin)
                        .then_some(end);
                }
                Some(opening_line::boundary(
                    source,
                    block.body.clone(),
                    header,
                    infer,
                    protected,
                    &mut plan.edits,
                ))
            } else {
                Some(header)
            }
        } else {
            Some(block.begin.end)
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

    fn parallel_paragraphs(&self, plan: &mut Boundaries<'_>) {
        let analysis = self.index.analysis;
        let config = &self.index.config.config;
        let model = analysis.model();
        if analysis.declared_environments().contains("Parallel")
            || config.syntax.environment_arguments.contains_key("Parallel")
            || config
                .syntax
                .inferred_environment_arguments
                .contains_key("Parallel")
            || [
                "ParallelLText",
                "ParallelRText",
                "ParallelPar",
                "Parallel",
                "endParallel",
            ]
            .iter()
            .any(|&name| {
                analysis.declared_commands().contains(name)
                    || config.syntax.commands.contains_key(name)
                    || config.syntax.environment_aliases.contains_key(name)
                    || config.breaks.rules.contains_key(name)
            })
            || config.breaks.categories.contains_key("command")
        {
            return;
        }
        for (i, block) in self.blocks.iter().enumerate() {
            if block.kind != BlockKind::Command || block.name != "ParallelLText" {
                continue;
            }
            let Some(parent) = block.parent else { continue };
            let env = &self.blocks[parent];
            let at = block.begin.start;
            if env.kind != BlockKind::Environment
                || env.name != "Parallel"
                || self.index.filecontents_ancestors[i]
                || !model.invocation_context_at(at).has_package("parallel")
            {
                continue;
            }
            // The environment's own header and closer can also move to separate
            // lines in this stage. Evaluate the same body on both passes.
            let start = self
                .index
                .header(parent)
                .max(syntax::line_start(self.source, at));
            let end = env.body.end.min(syntax::line_end(self.source, at));
            if start > at
                || !self.source[start..at].trim_matches([' ', '\t']).is_empty()
                || syntax::overlaps(&(at..end), self.protected)
            {
                continue;
            }
            let line = self.source[at..end].trim_end_matches([' ', '\t', '\r', '\n']);
            let is_builtin = |pos, name: &str| {
                model.invocation_rule(at + pos).is_none_or(|rule| {
                    rule.origin == crate::source_model::RuleOrigin::Builtin && rule.name == name
                })
            };
            let next_column = |pos, name: &str| {
                let (command, end) = syntax::command_at(line, pos)?;
                if command != name || !is_builtin(pos, name) {
                    return None;
                }
                let arg = line[end..].trim_start_matches([' ', '\t']);
                let close = syntax::balanced_end(arg, 0, b'{', b'}')?;
                let gap = &arg[close..];
                let next = gap.trim_start_matches([' ', '\t']);
                (next.len() < gap.len()).then_some(line.len() - next.len())
            };
            if let Some(right) = next_column(0, "ParallelLText")
                && let Some(par) = next_column(right, "ParallelRText")
                && &line[par..] == r"\ParallelPar"
                && is_builtin(par, "ParallelPar")
            {
                for pos in [at + right, at + par] {
                    plan.record(pos, BreakMode::Line, true, EditOrigin::Layout);
                }
            }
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
        self.package_command_boundaries(plan);
        if source.contains(r"\ParallelLText") {
            self.parallel_paragraphs(plan);
        }
        if source.contains(r"\schemestart") {
            for (pos, mode, before) in crate::packages::scheme_statement_layout::boundaries(
                source, tokens, config, analysis,
            ) {
                plan.record(pos, mode, before, EditOrigin::TableRow);
            }
        }
        for (pos, mode, origin) in super::row_boundaries(
            source,
            tokens,
            blocks,
            declared_environments,
            &self.index,
            protected,
            &mut plan.edits,
        ) {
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
        for (pos, mode, before) in crate::tikz::boundaries(source, blocks, config, protected, false)
        {
            // Only automatic path boundaries yield to an explicit environment
            // body preserve rule. Explicit path rules are recorded above.
            if before && plan.preserved_path_begins.contains(&pos) {
                continue;
            }
            let mode = if mode == BreakMode::CommentLine && self.foreach_path_breaks.contains(&pos)
            {
                BreakMode::Line
            } else {
                mode
            };
            plan.record(pos, mode, before, EditOrigin::TikzPath);
        }
    }

    fn package_command_boundaries(&self, plan: &mut Boundaries<'_>) {
        for pos in command_lists::environment_item_boundaries(
            self.source,
            self.tokens,
            self.index.config,
            self.index.analysis,
            self.protected,
        ) {
            let mode = if pos > 0 && self.source.as_bytes()[pos - 1].is_ascii_whitespace() {
                BreakMode::Line
            } else {
                BreakMode::CommentLine
            };
            plan.record(pos, mode, true, EditOrigin::Layout);
        }
        for block in command_lists::blocks(
            self.source,
            self.tokens,
            self.index.config,
            self.index.analysis,
            self.protected,
        ) {
            for pos in block.boundaries {
                let mode = if pos > 0 && self.source.as_bytes()[pos - 1].is_ascii_whitespace() {
                    BreakMode::Line
                } else {
                    BreakMode::CommentLine
                };
                plan.record(pos, mode, true, EditOrigin::Layout);
            }
        }
    }
}
