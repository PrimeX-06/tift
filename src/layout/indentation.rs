use super::{DocumentInput, Event, IndentMarker};
use crate::edit_plan::EditPlan;
use crate::parse_context::{ParseContext, ParsedText};
use crate::syntax::{self, BlockKind, SharedBlock as Block};
use crate::{CompiledConfig, FileKind, FormatError};
use std::collections::BTreeMap;
use std::ops::Range;

mod numbered;
mod package_continuations;
mod preamble;
mod struktex;

#[expect(
    clippy::too_many_lines,
    reason = "Indentation stages coordinate compatible edits and protected argument ranges in source order."
)]
pub(super) fn indent_with_argument_ranges<'s>(
    source: &'s str,
    kind: FileKind,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
    arguments: &[Range<usize>],
    history: Option<&mut crate::edit_plan::EditHistory>,
) -> Result<DocumentInput<'s>, FormatError> {
    let parsed = parsing.snapshot(source, true, true)?;
    let protected = &parsed.protected;
    let argument_literals = if arguments.is_empty() {
        &[][..]
    } else {
        parsed.literal_arguments(config)
    };
    let original_blocks = parsed.blocks.as_ref().expect("parsed structure");
    let (mut projected_blocks, configuration_ranges) =
        project_configurations(source, config, protected, original_blocks);
    let branch_commands = source.contains(r"\ifstrequal") || source.contains(r"\iftoggle");
    if branch_commands || source.contains(r"\schemestart") || source.contains(r"\beginnumbering") {
        let analysis = parsed.analysis(&config.config);
        let mut add = |owner: &Block, kind, body: Range<usize>| {
            let blocks = projected_blocks.get_or_insert_with(|| original_blocks.clone());
            blocks.push(Block {
                kind,
                name: owner.name.clone(),
                begin: owner.begin.clone(),
                end: body.end..body.end,
                body,
                parent: owner.parent,
                branches: Vec::new(),
            });
        };
        if branch_commands {
            for block in original_blocks.iter().filter(|b| {
                b.kind == BlockKind::Command && matches!(b.name.as_str(), "ifstrequal" | "iftoggle")
            }) {
                if let Some(body) = crate::packages::commands::etoolbox_branches(
                    source, block, config, &analysis, protected,
                ) {
                    add(block, BlockKind::Condition, body);
                }
            }
        }
        if source.contains(r"\beginnumbering") {
            numbered::reledmac_bodies(
                source,
                original_blocks,
                protected,
                config,
                &analysis,
                |block, body| {
                    add(block, BlockKind::Special, body);
                },
            );
        }
        if source.contains(r"\schemestart") {
            crate::packages::scheme_statement_layout::indent_bodies(
                original_blocks,
                config,
                &analysis,
                |owner, body| add(owner, BlockKind::Special, body),
            );
        }
    }
    if source.contains(r"\tabenum") || source.contains(r"\subtabenum") || source.contains(r"\ea") {
        let analysis = parsed.analysis(&config.config);
        for list in super::breaks::command_lists::blocks(
            source,
            parsed.tokens.as_deref().expect("parsed tokens"),
            config,
            &analysis,
            protected,
        ) {
            projected_blocks
                .get_or_insert_with(|| original_blocks.clone())
                .push(Block {
                    kind: BlockKind::Special,
                    name: list.name.into(),
                    begin: list.begin,
                    end: list.end,
                    body: list.body,
                    parent: None,
                    branches: Vec::new(),
                });
        }
    }
    struktex::project(
        source,
        config,
        parsed,
        original_blocks,
        &mut projected_blocks,
    );
    let blocks = projected_blocks.as_ref().unwrap_or(original_blocks);
    let mut events = Vec::new();
    // Validated indentation widths are bounded by 256. Events borrow slices
    // of one buffer or the configured literal instead of allocating per block.
    let spaces = " ".repeat(256);
    let mut branches = BTreeMap::new();
    let newlines = parsed.document.newlines();
    let indent = &config.config.indent;
    let algorithm_lines = if indent.algpseudocode
        && crate::packages::code_algorithms::needs_indentation(source)
    {
        let analysis = parsed.analysis(&config.config);
        crate::packages::code_algorithms::indent_lines(source, config, protected, &analysis, blocks)
    } else {
        BTreeMap::new()
    };
    let algorithm_unit = indent.unit_with_spaces("environment", "algorithmic", &spaces);
    let environment_depths =
        structured_depths(source, config, parsed, blocks, &spaces, &mut branches);
    let namespace_ranges = namespace_ranges(source, config, parsed);
    let mut package_splits = Vec::new();
    let mut package_relative = BTreeMap::new();
    let package_prefixes = package_continuations::line_prefixes(
        source,
        config,
        parsed,
        blocks,
        &spaces,
        &mut package_splits,
        &mut package_relative,
    );
    let layout = IndentLayout {
        source,
        config,
        blocks,
        protected,
        configuration_ranges: &configuration_ranges,
        original_count: original_blocks.len(),
        spaces: &spaces,
    };
    layout.marker_events(parsed, &mut events);
    layout.code_after_events(parsed, &mut events);
    layout.block_events(parsed, newlines, &mut events, &mut branches)?;
    layout.tcolorbox_branches(parsed, &mut branches);
    events.sort_unstable_by_key(|e| (e.pos, e.start));
    let preamble_end = layout.preamble_end(kind);
    let filecontents = layout.filecontents();
    let scope = LineScope {
        arguments,
        argument_literals,
        preamble_end,
        filecontents: &filecontents,
        algorithm_lines: &algorithm_lines,
        algorithm_unit,
        environment_depths: &environment_depths,
        namespace_ranges: &namespace_ranges,
        package_prefixes: &package_prefixes,
        package_splits: &package_splits,
        package_relative: &package_relative,
        branches: &branches,
    };
    let edits = layout.line_edits(parsed, &scope, &events);
    let (output, mappings) = edits.apply_borrowing_mapped(source)?;
    let output = DocumentInput::after_whitespace(source, output, parsing, &mappings);
    if let Some(history) = history {
        history.record(mappings);
    }
    Ok(output)
}

fn namespace_ranges(
    source: &str,
    config: &CompiledConfig,
    parsed: &ParsedText,
) -> Vec<Range<usize>> {
    if !source.contains(r"\pgfkeys") {
        return Vec::new();
    }
    let analysis = parsed.analysis(&config.config);
    let mut ranges = crate::argument_layout::namespace::namespace_indent_ranges(
        source, config, parsed, &analysis,
    );
    crate::ranges::merge_ranges(&mut ranges);
    ranges
}

fn structured_depths<'a>(
    source: &str,
    config: &'a CompiledConfig,
    parsed: &ParsedText,
    blocks: &[Block],
    spaces: &'a str,
    branches: &mut BTreeMap<usize, usize>,
) -> BTreeMap<usize, (&'a str, usize)> {
    let protected = &parsed.protected;
    let mut environment_depths = BTreeMap::new();
    if source.contains("outline") {
        numbered::outline_depths(source, blocks, parsed, config, |at, owner, level| {
            if level == 0 {
                // A normal paragraph drops only the enclosing outline's indentation.
                branches.insert(at, owner);
                return;
            }
            let unit = config
                .config
                .indent
                .unit_with_spaces("environment", "outline", spaces);
            environment_depths.insert(at, (unit, level - 1));
        });
    }
    if source.contains("theindex") || source.contains("prooftree") || source.contains("{tabbing}") {
        let analysis = parsed.analysis(&config.config);
        for block in blocks.iter().filter(|b| {
            b.kind == BlockKind::Environment
                && matches!(b.name.as_str(), "theindex" | "prooftree" | "tabbing")
        }) {
            if analysis
                .declared_environments()
                .contains(block.name.as_str())
                || config
                    .config
                    .syntax
                    .environment_arguments
                    .contains_key(block.name.as_str())
                || (syntax::overlaps(&block.body, protected)
                    && !(block.name == "prooftree"
                        && analysis
                            .model()
                            .invocation_context_at(block.begin.start)
                            .has_package("ebproof")
                        && protected
                            .iter()
                            .filter(|r| r.start < block.body.end && r.end > block.body.start)
                            .all(|r| {
                                source[r.clone()]
                                    .trim_matches(['{', '}'])
                                    .bytes()
                                    .all(|b| b.is_ascii_digit())
                            })))
            {
                continue;
            }
            let unit = config
                .config
                .indent
                .unit_with_spaces("environment", &block.name, spaces);
            let depths = super::structured_lines::depths(
                source,
                block.body.clone(),
                &block.name,
                &analysis,
                config,
            );
            environment_depths.extend(depths.into_iter().map(|(at, depth)| (at, (unit, depth))));
        }
    }
    environment_depths
}

fn project_configurations(
    source: &str,
    config: &CompiledConfig,
    protected: &[Range<usize>],
    original_blocks: &[Block],
) -> (Option<Vec<Block>>, Vec<Range<usize>>) {
    let mut projected_blocks = None;
    let mut configuration_ranges = Vec::new();
    for (owner, block) in original_blocks.iter().enumerate() {
        if block.kind != BlockKind::Command {
            continue;
        }
        let Some(range) = protected
            .get(protected.partition_point(|range| range.end <= block.begin.end))
            .filter(|range| range.start == block.begin.end && range.end == block.end.end)
        else {
            continue;
        };
        let Some(local) = crate::packages::indexing::configuration_layout(
            &source[block.begin.start..range.end],
            &block.name,
            config,
        ) else {
            continue;
        };
        let blocks = projected_blocks.get_or_insert_with(|| original_blocks.to_vec());
        let base = blocks.len();
        for mut child in local.into_iter().skip(1) {
            child.begin =
                child.begin.start + block.begin.start..child.begin.end + block.begin.start;
            child.body = child.body.start + block.begin.start..child.body.end + block.begin.start;
            child.end = child.end.start + block.begin.start..child.end.end + block.begin.start;
            child.parent = child.parent.map(|parent| {
                if parent == 0 {
                    owner
                } else {
                    base + parent - 1
                }
            });
            for (_, branch) in &mut child.branches {
                *branch = branch.start + block.begin.start..branch.end + block.begin.start;
            }
            blocks.push(child);
        }
        configuration_ranges.push(range.clone());
    }
    (projected_blocks, configuration_ranges)
}

struct IndentLayout<'a> {
    source: &'a str,
    config: &'a CompiledConfig,
    blocks: &'a [Block],
    protected: &'a [Range<usize>],
    configuration_ranges: &'a [Range<usize>],
    original_count: usize,
    spaces: &'a str,
}

struct LineContent<'a> {
    offset: usize,
    line: &'a str,
    body: &'a str,
    content_end: usize,
}

impl<'a> LineContent<'a> {
    fn new(
        config: &CompiledConfig,
        protected: &[Range<usize>],
        offset: usize,
        line: &'a str,
    ) -> Self {
        let ending = if line.ends_with("\r\n") {
            "\r\n"
        } else if line.ends_with('\n') {
            "\n"
        } else {
            ""
        };
        let body = &line[..line.len() - ending.len()];
        let trimmed = super::trailing_content_end(body);
        let content_end = if config.config.whitespace.remove_trailing
            && !syntax::overlaps(&(offset + trimmed..offset + body.len()), protected)
        {
            trimmed
        } else {
            body.len()
        };
        Self {
            offset,
            line,
            body,
            content_end,
        }
    }

    fn is_blank(&self) -> bool {
        self.body.trim_matches([' ', '\t']).is_empty()
    }

    fn edit_blank(&self, edits: &mut EditPlan<'static>, blanks: usize, maximum: Option<usize>) {
        if maximum.is_some_and(|maximum| blanks > maximum) {
            edits.replace(self.offset..self.offset + self.line.len(), "");
        } else if self.content_end < self.body.len() {
            edits.replace(
                self.offset + self.content_end..self.offset + self.body.len(),
                "",
            );
        }
    }

    fn edit_trailing(&self, edits: &mut EditPlan<'static>) {
        if self.content_end < self.body.len() {
            edits.replace(
                self.offset + self.content_end..self.offset + self.body.len(),
                "",
            );
        }
    }
}

struct LineScope<'a> {
    arguments: &'a [Range<usize>],
    argument_literals: &'a [Range<usize>],
    preamble_end: Option<usize>,
    filecontents: &'a [Range<usize>],
    algorithm_lines: &'a BTreeMap<usize, usize>,
    algorithm_unit: &'a str,
    environment_depths: &'a BTreeMap<usize, (&'a str, usize)>,
    namespace_ranges: &'a [Range<usize>],
    package_prefixes: &'a BTreeMap<usize, String>,
    package_splits: &'a [(Range<usize>, String)],
    package_relative: &'a BTreeMap<usize, (usize, usize)>,
    branches: &'a BTreeMap<usize, usize>,
}

impl<'a> IndentLayout<'a> {
    fn tcolorbox_branches(&self, parsed: &ParsedText, branches: &mut BTreeMap<usize, usize>) {
        let config = &self.config.config;
        if !self.source.contains(r"\tcblower")
            || config.syntax.commands.contains_key("tcblower")
            || config
                .syntax
                .environment_arguments
                .contains_key("tcolorbox")
        {
            return;
        }
        let analysis = parsed.analysis(config);
        if analysis.declared_commands().contains("tcblower")
            || analysis.declared_environments().contains("tcolorbox")
        {
            return;
        }
        for block in self.blocks {
            if block.kind != BlockKind::Command || block.name != "tcblower" {
                continue;
            }
            let Some(parent) = block.parent else {
                continue;
            };
            let owner = &self.blocks[parent];
            if owner.kind != BlockKind::Environment || owner.name != "tcolorbox" {
                continue;
            }
            // Branch lookup already requires the command to be first on its line.
            let tail = self.source[block.begin.end..].trim_start_matches([' ', '\t']);
            if tail.is_empty() || tail.starts_with(['%', '\r', '\n']) {
                branches.insert(block.begin.start, parent);
            }
        }
    }

    fn marker_events(&self, parsed: &ParsedText, events: &mut Vec<Event<'a>>) {
        let config = self.config;
        let blocks = self.blocks;
        let source = self.source;
        let indent = &config.config.indent;
        let spaces = self.spaces;
        let markers = [
            (
                config.config.beamer.indent_for("columns") && source.contains(r"\column"),
                IndentMarker {
                    command: "column",
                    environment: "columns",
                    signature: b"dog",
                    unit_category: "environment",
                },
            ),
            (
                config.config.tikz.enabled
                    && config.config.tikz.pgfplots.indent_panels
                    && source.contains(r"\nextgroupplot"),
                IndentMarker {
                    command: "nextgroupplot",
                    environment: "groupplot",
                    signature: b"o",
                    unit_category: "environment",
                },
            ),
            (
                indent.bibliography_items && source.contains(r"\bibitem"),
                IndentMarker {
                    command: "bibitem",
                    environment: "thebibliography",
                    signature: b"og",
                    unit_category: "item",
                },
            ),
            (
                config.config.beamer.indent_for("overprint") && source.contains(r"\onslide"),
                IndentMarker {
                    command: "onslide",
                    environment: "overprint",
                    signature: b"",
                    unit_category: "environment",
                },
            ),
        ];
        let mut markers = markers
            .iter()
            .filter(|(enabled, marker)| {
                *enabled
                    && !config.config.syntax.commands.contains_key(marker.command)
                    && !config
                        .config
                        .syntax
                        .environment_arguments
                        .contains_key(marker.environment)
            })
            .peekable();
        if markers.peek().is_some() {
            let analysis = parsed.analysis(&config.config);
            let commands = analysis.declared_commands();
            let environments = analysis.declared_environments();
            for (_, marker) in markers {
                if !commands.contains(marker.command) && !environments.contains(marker.environment)
                {
                    super::marker_indent_events(
                        source,
                        blocks,
                        marker,
                        indent.unit_with_spaces(marker.unit_category, marker.command, spaces),
                        events,
                    );
                }
            }
        }
        self.beamer_onslide_events(parsed, events);
        if indent.fitchproof && source.contains("fitchproof") && source.contains(r"\open") {
            let unit = indent.unit_with_spaces("environment", "fitchproof", spaces);
            if !unit.is_empty() {
                let original = &blocks[..self.original_count];
                numbered::fitchproof_events(source, original, parsed, config, unit, events);
            }
        }
    }

    fn beamer_onslide_events(&self, parsed: &ParsedText, events: &mut Vec<Event<'a>>) {
        let config = self.config;
        let source = self.source;
        let blocks = self.blocks;
        let indent = &config.config.indent;
        let spaces = self.spaces;
        if config.config.beamer.indent_for("onslide") && source.contains(r"\onslide") {
            let analysis = parsed.analysis(&config.config);
            if analysis.model().document_class() == Some("beamer")
                && !analysis.has_translation_risk()
                && ["onslide", "frame", "endframe"].iter().all(|name| {
                    !analysis.declared_commands().contains(*name)
                        && !config.config.syntax.commands.contains_key(*name)
                        && !config
                            .config
                            .protect
                            .commands
                            .iter()
                            .any(|entry| entry == name)
                })
                && !analysis.declared_environments().contains("frame")
                && !config
                    .config
                    .protect
                    .environments
                    .iter()
                    .any(|name| name == "frame")
                && !config
                    .config
                    .syntax
                    .environment_arguments
                    .contains_key("endframe")
                && analysis.model().conditionals().is_empty()
                && !config
                    .config
                    .syntax
                    .environment_arguments
                    .contains_key("frame")
                && config.config.syntax.command_import_events.is_empty()
            {
                let frames: std::collections::BTreeSet<_> = blocks
                    .iter()
                    .enumerate()
                    .filter(|(_, block)| {
                        block.kind == BlockKind::Environment && block.name == "frame"
                    })
                    .filter(|(_, block)| {
                        flat_onslide_frame(source, block, blocks, self.protected, &analysis)
                    })
                    .map(|(index, _)| index)
                    .collect();
                super::marker_indent_events_in(
                    source,
                    blocks,
                    &IndentMarker {
                        command: "onslide",
                        environment: "frame",
                        signature: b"",
                        unit_category: "environment",
                    },
                    indent.unit_with_spaces("environment", "onslide", spaces),
                    events,
                    |parent| frames.contains(&parent),
                );
            }
        }
    }

    fn code_after_events(&self, parsed: &ParsedText, events: &mut Vec<Event<'a>>) {
        let config = self.config;
        let blocks = self.blocks;
        let source = self.source;
        let indent = &config.config.indent;
        let spaces = self.spaces;
        if source.contains(r"\CodeAfter") {
            let analysis = parsed.analysis(&config.config);
            for (marker, parent) in
                crate::packages::tables::code_after_markers(blocks, &config.config, &analysis)
            {
                let block = &blocks[marker];
                let environment = &blocks[parent];
                let after = super::environment_argument_range(
                    source,
                    block.begin.end,
                    environment.body.end,
                    b'o',
                )
                .map_or(block.begin.end, |range| range.end);
                events.push(Event {
                    pos: after,
                    block: marker,
                    start: true,
                    unit: indent.unit_with_spaces("environment", &environment.name, spaces),
                });
                events.push(Event {
                    pos: environment.body.end,
                    block: marker,
                    start: false,
                    unit: "",
                });
            }
        }
    }

    fn block_events(
        &self,
        parsed: &ParsedText,
        newlines: &[usize],
        events: &mut Vec<Event<'a>>,
        branches: &mut BTreeMap<usize, usize>,
    ) -> Result<(), FormatError> {
        let blocks = self.blocks;
        let configuration_ranges = self.configuration_ranges;
        // An unnamed TikZ matrix can also be parsed as a mandatory argument.
        let matrix_arguments = std::cell::LazyCell::new(|| {
            blocks
                .iter()
                .filter(|block| {
                    block.kind == BlockKind::MandatoryArgument
                        && matches!(block.name.as_str(), "matrix" | "node")
                })
                .map(|block| &block.body)
                .collect::<std::collections::HashSet<_>>()
        });
        for (i, block) in blocks.iter().enumerate() {
            if block.kind == BlockKind::TikzPath
                && block.name == "tikz-matrix-body"
                && self.config.config.tikz_spacing()
                && self.config.config.breaks.enabled
                && matrix_arguments.contains(&block.body)
            {
                continue;
            }
            if i < self.original_count
                && configuration_ranges
                    .get(
                        configuration_ranges
                            .partition_point(|range| range.end <= block.begin.start),
                    )
                    .is_some_and(|range| {
                        range.start <= block.begin.start && block.end.end <= range.end
                    })
            {
                continue;
            }
            let newline = newlines.partition_point(|&pos| pos < block.body.start);
            if block.body.start >= block.body.end
                || block.kind != BlockKind::Loop
                    && newlines
                        .get(newline)
                        .is_none_or(|&pos| pos >= block.body.end)
            {
                continue;
            }
            let unit = super::indentation_unit(block, self.config, self.spaces)?;
            if unit.is_empty() {
                continue;
            }
            // The optional argument owns its indentation. Start the frame body
            // only after the package's header reader has consumed its options.
            let body_start = if block.kind == BlockKind::Environment
                && block.name == "mdframed"
                && let analysis = parsed.analysis(&self.config.config)
                && !analysis.declared_environments().contains("mdframed")
                && analysis
                    .model()
                    .invocation_context_at(block.begin.start)
                    .has_package("mdframed")
                && !self
                    .config
                    .config
                    .syntax
                    .environment_arguments
                    .contains_key("mdframed")
            {
                super::environment_header_end(
                    self.source,
                    block.body.clone(),
                    &block.name,
                    &self.config.config,
                    &analysis,
                )
            } else {
                block.body.start
            };
            if body_start >= block.body.end {
                continue;
            }
            events.push(Event {
                pos: body_start,
                block: i,
                start: true,
                unit,
            });
            events.push(Event {
                pos: block.body.end,
                block: i,
                start: false,
                unit: "",
            });
            for (_, branch) in &block.branches {
                branches.insert(branch.start, i);
            }
        }
        Ok(())
    }

    fn preamble_end(&self, kind: FileKind) -> Option<usize> {
        let blocks = self.blocks;
        let config = self.config;
        if matches!(kind, FileKind::Tex | FileKind::Tikz) && !config.config.preamble.indent {
            blocks
                .iter()
                .filter(|b| {
                    b.kind == BlockKind::Environment
                        && b.name == "document"
                        && !super::has_filecontents_ancestor(b, blocks, config)
                })
                .map(|b| b.begin.start)
                .min()
        } else {
            None
        }
    }

    fn filecontents(&self) -> Vec<Range<usize>> {
        let blocks = self.blocks;
        let config = self.config;
        let mut filecontents: Vec<Range<usize>> = blocks
            .iter()
            .filter(|b| {
                b.kind == BlockKind::Environment
                    && config
                        .config
                        .protect
                        .file_contents
                        .iter()
                        .any(|name| name == b.name.as_str())
            })
            .map(|b| b.body.clone())
            .collect();
        filecontents.sort_by_key(|r| r.start);
        filecontents
    }

    fn preserve_line(
        &self,
        scope: &LineScope<'_>,
        cursor: &IndentCursor<'_>,
        offset: usize,
        first: usize,
        line: &str,
        algorithm_depth: Option<usize>,
    ) -> bool {
        let protected = self.protected;
        let in_protected = protected
            .get(protected.partition_point(|range| range.end <= offset))
            .filter(|range| {
                range.start <= offset
                    || range.start == first
                        && syntax::env_at(self.source, first).is_some_and(|(_, begin, _)| begin)
            })
            .is_some_and(|range| range.start < offset || self.source[range.clone()].contains('\n'));
        let literals = scope.argument_literals;
        let in_argument_literal = literals
            .get(literals.partition_point(|range| range.end <= offset))
            .is_some_and(|range| range.start < offset);
        let configuration = self.configuration_ranges;
        let in_configuration = configuration
            .get(configuration.partition_point(|range| range.end <= first))
            .is_some_and(|range| range.contains(&first));
        in_protected && !in_configuration && algorithm_depth.is_none()
            || in_argument_literal
            || line.contains('\u{3000}')
                && line.split('&').any(|cell| {
                    let text = cell.trim_ascii();
                    text.starts_with('\u{3000}') || text.ends_with('\u{3000}')
                })
                && cursor.active.keys().any(|&index| {
                    self.blocks.get(index).is_some_and(|block| {
                        block.kind == BlockKind::Environment
                            && crate::packages::tables::is_table(&block.name)
                    })
                })
            || in_configuration && line.trim_matches([' ', '\t', '\r', '\n']).is_empty()
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Indentation decisions share line state and edit boundaries."
    )]
    fn line_edits(
        &self,
        parsed: &ParsedText,
        scope: &LineScope<'_>,
        events: &[Event<'_>],
    ) -> EditPlan<'static> {
        let source = self.source;
        let protected = self.protected;
        let config = self.config;
        let arguments = scope.arguments;
        let mut edits = crate::edit_plan::EditPlan::new();
        let preamble_lines = if arguments.is_empty() {
            preamble::normalized_lines(source, config, parsed)
        } else {
            BTreeMap::new()
        };
        for (range, replacement) in scope.package_splits {
            edits.replace(range.clone(), replacement.clone());
        }
        let mut cursor = IndentCursor::default();
        let mut blanks = 0usize;
        let mut resolved_package_columns = BTreeMap::new();
        let page_styles = preamble::page_style_bodies(
            source,
            &config.config,
            parsed,
            scope.preamble_end.unwrap_or_default(),
        );
        for (offset, line) in parsed.document.lines() {
            let start = line.len() - line.trim_start_matches([' ', '\t']).len();
            let first = offset + start;
            cursor.advance(first, events);
            if let Some(replacement) = preamble_lines.get(&offset) {
                if line != replacement {
                    edits.replace(offset..offset + line.len(), replacement.clone());
                }
                continue;
            }
            // Argument expansion owns only its changed groups. Other lines may
            // already carry mathematical continuation or alignment indentation.
            let argument = arguments
                .get(arguments.partition_point(|argument| argument.end <= first))
                .filter(|argument| argument.contains(&first));
            if !arguments.is_empty() && argument.is_none() {
                continue;
            }
            let algorithm_depth = scope.algorithm_lines.get(&first).copied();
            if self.preserve_line(scope, &cursor, offset, first, line, algorithm_depth) {
                blanks = 0;
                continue;
            }
            let content = LineContent::new(config, protected, offset, line);
            if content.is_blank() {
                blanks += 1;
                content.edit_blank(
                    &mut edits,
                    blanks,
                    config.config.whitespace.blank_lines.limit(),
                );
                continue;
            }
            blanks = 0;
            let in_preamble = scope.preamble_end.is_some_and(|end| first < end)
                && !syntax::is_protected(first, scope.filecontents);
            let preamble_argument = argument
                .or_else(|| {
                    page_styles
                        .get(page_styles.partition_point(|range| range.end <= first))
                        .filter(|range| range.contains(&first))
                })
                .filter(|_| in_preamble);
            if in_preamble && preamble_argument.is_none() {
                content.edit_trailing(&mut edits);
                continue;
            }
            if line[start..].starts_with(r"\item")
                && syntax::command_at(source, first).is_some_and(|(name, _)| name == "item")
                && let Some(list) = cursor.active.keys().rev().find_map(|&index| {
                    self.blocks
                        .get(index)
                        .filter(|block| block.kind == BlockKind::Environment)
                })
                && parsed
                    .analysis(&config.config)
                    .model()
                    .list_has_spaced_end(list.begin.start)
            {
                content.edit_trailing(&mut edits);
                continue;
            }
            let normal_prefix = self.prefix(
                &mut cursor,
                scope,
                preamble_argument,
                first,
                algorithm_depth,
            );
            let prefix = self.package_line_prefix(
                scope,
                offset,
                normal_prefix,
                &mut resolved_package_columns,
            );
            if prefix.as_ref() != &line[..start] {
                edits.replace(offset..offset + start, prefix.into_owned());
            }
            content.edit_trailing(&mut edits);
        }
        edits
    }

    fn package_line_prefix<'p>(
        &self,
        scope: &'p LineScope<'p>,
        offset: usize,
        normal_prefix: std::borrow::Cow<'p, str>,
        resolved_columns: &mut BTreeMap<usize, usize>,
    ) -> std::borrow::Cow<'p, str> {
        let maximum = self.config.config.indent.maximum.unwrap_or(usize::MAX);
        let normal_column =
            crate::wrap::display_width(normal_prefix.as_ref(), 0, self.config.config.indent.width);
        if scope
            .package_relative
            .values()
            .any(|(plot_line, _)| *plot_line == offset)
        {
            resolved_columns.insert(offset, normal_column);
        }
        scope.package_prefixes.get(&offset).map_or_else(
            || {
                if let Some((plot_line, unit)) = scope.package_relative.get(&offset) {
                    let plot_column = resolved_columns
                        .get(plot_line)
                        .copied()
                        .unwrap_or(normal_column);
                    std::borrow::Cow::Owned(" ".repeat((plot_column + unit).min(maximum)))
                } else {
                    normal_prefix
                }
            },
            |prefix| std::borrow::Cow::Borrowed(prefix.as_str()),
        )
    }

    fn prefix<'p>(
        &self,
        cursor: &'p mut IndentCursor<'_>,
        scope: &LineScope<'_>,
        preamble_argument: Option<&Range<usize>>,
        first: usize,
        algorithm_depth: Option<usize>,
    ) -> std::borrow::Cow<'p, str> {
        let source = self.source;
        let blocks = self.blocks;
        let config = self.config;
        let indent = &config.config.indent;
        let algorithm_unit = scope.algorithm_unit;
        let branches = scope.branches;
        let active = &cursor.active;
        if cursor.dirty {
            cursor.cached_prefix.clear();
            for value in active.values() {
                cursor.cached_prefix.push_str(value);
            }
            cursor.dirty = false;
        }
        let branch = branches.get(&first);
        let mut prefix = match (preamble_argument, branch) {
            (Some(argument), _) => {
                // Preamble layout outside the edited argument remains preserved.
                // Its original line prefix supplies the base; only the selected
                // argument's internal blocks add new structural indentation.
                let line_start = source[..argument.start].rfind('\n').map_or(0, |i| i + 1);
                let mut prefix: String = source[line_start..argument.start]
                    .chars()
                    .take_while(|c| matches!(c, ' ' | '\t'))
                    .collect();
                for (&block, value) in active {
                    if blocks[block].begin.start >= argument.start
                        && blocks[block].end.end <= argument.end
                        && branch != Some(&block)
                    {
                        prefix.push_str(value);
                    }
                }
                std::borrow::Cow::Owned(prefix)
            }
            (None, Some(&i)) => {
                let mut prefix = String::new();
                for (&block, value) in active {
                    if block != i {
                        prefix.push_str(value);
                    }
                }
                std::borrow::Cow::Owned(prefix)
            }
            (None, None) => std::borrow::Cow::Borrowed(cursor.cached_prefix.as_str()),
        };
        if let Some(depth) = algorithm_depth.filter(|&depth| depth > 0) {
            let depth = depth.min(indent.maximum.unwrap_or(usize::MAX));
            prefix.to_mut().push_str(&algorithm_unit.repeat(depth));
        }
        if let Some(&(unit, depth)) = scope.environment_depths.get(&first) {
            prefix
                .to_mut()
                .push_str(&unit.repeat(depth.min(indent.maximum.unwrap_or(usize::MAX))));
        }
        if syntax::is_protected(first, scope.namespace_ranges) {
            prefix
                .to_mut()
                .push_str(&indent.unit("mandatory-argument", "argument"));
        }
        if let Some(maximum) = config.config.indent.maximum {
            let mut width = 0usize;
            let mut length = 0usize;
            for c in prefix.chars() {
                let next = if c == '\t' {
                    config.config.indent.width
                } else {
                    1
                };
                if width + next > maximum {
                    break;
                }
                width += next;
                length += c.len_utf8();
            }
            if length < prefix.len() {
                prefix.to_mut().truncate(length);
            }
        }
        prefix
    }
}

// A declaration's overlay state is not TeX-group-local. Reject the whole
// frame before adding marker events rather than guessing where groups end.
fn flat_onslide_frame(
    source: &str,
    frame: &Block,
    blocks: &[Block],
    protected: &[Range<usize>],
    analysis: &crate::source_analysis::SourceAnalysis<'_>,
) -> bool {
    if syntax::overlaps(&frame.body, protected)
        || analysis.model().conditionals().iter().any(|conditional| {
            conditional.span.start < frame.end.end && frame.begin.start < conditional.span.end
        })
        || blocks.iter().any(|owner| {
            owner.begin.start < frame.begin.start
                && frame.end.end <= owner.end.end
                && !(owner.kind == BlockKind::Environment && owner.name == "document")
        })
    {
        return false;
    }
    let mut cursor = frame.body.start;
    // Start with the plain header subset: no options or overlay/mode selectors.
    // Titles and subtitles remain opaque header data, not nested body groups.
    for _ in 0..2 {
        let next = crate::trivia::skip_until(source, cursor, frame.body.end);
        if matches!(source.as_bytes().get(next), Some(b'[' | b'<')) {
            return false;
        }
        if source.as_bytes().get(next) != Some(&b'{') {
            break;
        }
        let Some(end) =
            syntax::balanced_end(source, next, b'{', b'}').filter(|end| *end <= frame.body.end)
        else {
            return false;
        };
        if source[next + 1..end - 1].contains(['\\', '{', '}', '$', '#', '^', '_', '&', '%']) {
            return false;
        }
        cursor = end;
    }
    let body = &source[cursor..frame.body.end];
    let mut offset = cursor;
    let mut found = false;
    for line in body.split_inclusive('\n') {
        let first = offset + line.len() - line.trim_start_matches([' ', '\t']).len();
        offset += line.len();
        let text = source[first..offset].trim_end();
        if text.is_empty() || text.starts_with('%') {
            continue;
        }
        if let Some(("onslide", end)) = syntax::command_at(source, first) {
            let Some(spec) = super::environment_argument_range(source, end, frame.body.end, b'd')
            else {
                return false;
            };
            if !literal_overlay(&source[spec.start + 1..spec.end - 1])
                || source.as_bytes().get(crate::trivia::skip_until(
                    source,
                    spec.end,
                    frame.body.end,
                )) == Some(&b'{')
            {
                return false;
            }
            let Some(rest) = source.get(spec.end..offset) else {
                return false;
            };
            if !(rest.trim().is_empty() || rest.trim_start().starts_with('%')) {
                return false;
            }
            found = true;
        } else {
            // Ordinary flat text only: unknown macros, groups, environments,
            // math shifts and other overlay commands all invalidate the frame.
            let text = text.split('%').next().unwrap_or("");
            if text.contains(['\\', '{', '}', '$', '#', '^', '_', '&']) {
                return false;
            }
        }
    }
    found
}

fn literal_overlay(spec: &str) -> bool {
    !spec.is_empty()
        && spec.split(',').all(|item| {
            let mut bounds = item.trim_ascii().split('-');
            let first = bounds.next().unwrap_or("");
            let second = bounds.next();
            bounds.next().is_none()
                && first.bytes().all(|byte| byte.is_ascii_digit())
                && second.is_none_or(|bound| bound.bytes().all(|byte| byte.is_ascii_digit()))
                && (!first.is_empty() || second.is_some_and(|bound| !bound.is_empty()))
        })
}

#[derive(Default)]
struct IndentCursor<'a> {
    active: BTreeMap<usize, &'a str>,
    event: usize,
    cached_prefix: String,
    dirty: bool,
}

impl<'a> IndentCursor<'a> {
    fn advance(&mut self, first: usize, events: &[Event<'a>]) {
        while self.event < events.len() && events[self.event].pos <= first {
            let e = &events[self.event];
            if e.start {
                self.active.insert(e.block, e.unit);
            } else {
                self.active.remove(&e.block);
            }
            self.event += 1;
            self.dirty = true;
        }
    }
}
