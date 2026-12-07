use super::{Event, IndentMarker, StageText};
use crate::edit_plan::EditPlan;
use crate::parse_context::{ParseContext, ParsedText};
use crate::syntax::{self, BlockKind, SharedBlock as Block};
use crate::{CompiledConfig, FileKind, FormatError};
use std::collections::BTreeMap;
use std::ops::Range;

pub(super) fn indent_with_argument_ranges<'s>(
    source: &'s str,
    kind: FileKind,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
    arguments: &[Range<usize>],
    history: Option<&mut crate::edit_plan::EditHistory>,
) -> Result<StageText<'s>, FormatError> {
    let parsed = parsing.snapshot(source, true, true)?;
    let protected = &parsed.protected;
    let argument_literals = if arguments.is_empty() {
        Vec::new()
    } else {
        let analysis = parsed.analysis(&config.config);
        crate::argument_layout::literal_argument_ranges(
            source,
            config,
            protected,
            analysis.declared_commands(),
            analysis.model().tokens(),
        )
    };
    let original_blocks = parsed.blocks.as_ref().expect("parsed structure");
    let (projected_blocks, configuration_ranges) =
        project_configurations(source, config, protected, original_blocks);
    let blocks = projected_blocks.as_ref().unwrap_or(original_blocks);
    let mut events = Vec::new();
    // Validated indentation widths are bounded by 256. Events borrow slices
    // of one buffer or the configured literal instead of allocating per block.
    let spaces = " ".repeat(256);
    let mut branches = BTreeMap::new();
    let newlines = parsed.document.newlines();
    let indent = &config.config.indent;
    let algorithm_lines = if indent.algpseudocode && source.contains("algorithmic") {
        let analysis = parsed.analysis(&config.config);
        crate::packages::code_algorithms::indent_lines(source, config, protected, &analysis)
    } else {
        BTreeMap::new()
    };
    let algorithm_unit = indent.unit_with_spaces("environment", "algorithmic", &spaces);
    let environment_depths = structured_depths(source, config, parsed, blocks, &spaces);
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
    layout.block_events(newlines, &mut events, &mut branches)?;
    events.sort_unstable_by_key(|e| (e.pos, e.start));
    let preamble_end = layout.preamble_end(kind);
    let filecontents = layout.filecontents();
    let scope = LineScope {
        arguments,
        argument_literals: &argument_literals,
        preamble_end,
        filecontents: &filecontents,
        algorithm_lines: &algorithm_lines,
        algorithm_unit,
        environment_depths: &environment_depths,
        branches: &branches,
    };
    let edits = layout.line_edits(parsed, &scope, &events);
    let (output, mappings) = edits.apply_borrowing_mapped(source)?;
    let output = StageText::after_whitespace(source, output, parsing, &mappings);
    if let Some(history) = history {
        history.record(mappings);
    }
    Ok(output)
}

fn structured_depths<'a>(
    source: &str,
    config: &'a CompiledConfig,
    parsed: &ParsedText,
    blocks: &[Block],
    spaces: &'a str,
) -> BTreeMap<usize, (&'a str, usize)> {
    let protected = &parsed.protected;
    let mut environment_depths = BTreeMap::new();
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

struct LineScope<'a> {
    arguments: &'a [Range<usize>],
    argument_literals: &'a [Range<usize>],
    preamble_end: Option<usize>,
    filecontents: &'a [Range<usize>],
    algorithm_lines: &'a BTreeMap<usize, usize>,
    algorithm_unit: &'a str,
    environment_depths: &'a BTreeMap<usize, (&'a str, usize)>,
    branches: &'a BTreeMap<usize, usize>,
}

impl<'a> IndentLayout<'a> {
    fn marker_events(&self, parsed: &ParsedText, events: &mut Vec<Event<'a>>) {
        let config = self.config;
        let blocks = self.blocks;
        let source = self.source;
        let indent = &config.config.indent;
        let spaces = self.spaces;
        let markers = [
            (
                indent.beamer_columns && source.contains(r"\column"),
                IndentMarker {
                    command: "column",
                    environment: "columns",
                    signature: b"dog",
                    unit_category: "environment",
                },
            ),
            (
                indent.pgfplots_panels && source.contains(r"\nextgroupplot"),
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
                indent.beamer_overprint && source.contains(r"\onslide"),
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
                crate::package_tables::code_after_markers(blocks, &config.config, &analysis)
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
        newlines: &[usize],
        events: &mut Vec<Event<'a>>,
        branches: &mut BTreeMap<usize, usize>,
    ) -> Result<(), FormatError> {
        let blocks = self.blocks;
        let configuration_ranges = self.configuration_ranges;
        for (i, block) in blocks.iter().enumerate() {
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
            events.push(Event {
                pos: block.body.start,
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
        if matches!(kind, FileKind::Tex | FileKind::Tikz) && !config.config.indent.preamble {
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

    fn line_edits(
        &self,
        parsed: &ParsedText,
        scope: &LineScope<'_>,
        events: &[Event<'_>],
    ) -> EditPlan<'static> {
        let source = self.source;
        let protected = self.protected;
        let configuration_ranges = self.configuration_ranges;
        let config = self.config;
        let arguments = scope.arguments;
        let argument_literals = scope.argument_literals;
        let preamble_end = scope.preamble_end;
        let filecontents = scope.filecontents;
        let algorithm_lines = scope.algorithm_lines;
        let mut edits = crate::edit_plan::EditPlan::new();
        let mut cursor = IndentCursor::default();
        let mut blanks = 0usize;
        for (offset, line) in parsed.document.lines() {
            let start = line.len() - line.trim_start_matches([' ', '\t']).len();
            let first = offset + start;
            cursor.advance(first, events);
            // Argument expansion owns only its changed groups. Other lines may
            // already carry mathematical continuation or alignment indentation.
            if !arguments.is_empty()
                && arguments
                    .get(arguments.partition_point(|argument| argument.end <= first))
                    .is_none_or(|argument| first < argument.start)
            {
                continue;
            }
            let protected_index = protected.partition_point(|r| r.end <= offset);
            let in_protected = protected
                .get(protected_index)
                .filter(|r| r.start <= offset)
                .is_some_and(|r| r.start < offset || source[r.clone()].contains('\n'));
            let in_argument_literal = argument_literals
                .get(argument_literals.partition_point(|r| r.end <= offset))
                .is_some_and(|r| r.start < offset);
            let in_preamble = preamble_end.is_some_and(|end| first < end)
                && !syntax::is_protected(first, filecontents);
            let preamble_argument = in_preamble
                .then(|| {
                    arguments
                        .get(arguments.partition_point(|argument| argument.end <= first))
                        .filter(|argument| argument.contains(&first))
                })
                .flatten();
            let in_configuration = configuration_ranges
                .get(configuration_ranges.partition_point(|range| range.end <= first))
                .is_some_and(|range| range.contains(&first));
            let algorithm_depth = algorithm_lines.get(&first).copied();
            if in_protected && !in_configuration && algorithm_depth.is_none()
                || in_argument_literal
                || in_configuration && line.trim_matches([' ', '\t', '\r', '\n']).is_empty()
            {
                blanks = 0;
                continue;
            }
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
            if body.trim_matches([' ', '\t']).is_empty() {
                blanks += 1;
                let maximum = config.config.whitespace.blank_lines.limit();
                if maximum.is_some_and(|maximum| blanks > maximum) {
                    edits.replace(offset..offset + line.len(), "");
                } else if content_end < body.len() {
                    edits.replace(offset + content_end..offset + body.len(), "");
                }
                continue;
            }
            blanks = 0;
            if in_preamble && preamble_argument.is_none() {
                if content_end < body.len() {
                    edits.replace(offset + content_end..offset + body.len(), "");
                }
                continue;
            }
            let prefix = self.prefix(
                &mut cursor,
                scope,
                preamble_argument,
                first,
                algorithm_depth,
            );
            if prefix.as_ref() != &line[..start] {
                edits.replace(offset..offset + start, prefix.into_owned());
            }
            if content_end < body.len() {
                edits.replace(offset + content_end..offset + body.len(), "");
            }
        }
        edits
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
