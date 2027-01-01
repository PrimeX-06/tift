//! Direct raster items, after ordinary line breaking and indentation.

use super::{ArgumentsMode, column, command_rules::PackageCalls, punctuation, trim_region};
use crate::edit_plan::{EditPlan, RuleEdits};
use crate::layout::environment_argument_range;
use crate::parse_context::ParseContext;
use crate::syntax::{self, BlockKind, SharedBlock as Block};
use crate::{CompiledConfig, FormatError, trivia};
use std::collections::BTreeMap;
use std::ops::Range;

const ITEM: &str = "tcbitem";
const ENV: &str = "tcbitemize";

pub fn collect_edits(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<RuleEdits, FormatError> {
    let mut plan = RuleEdits::default();
    let settings = &config.config;
    if !settings.breaks.enabled
        || settings.arguments.mode == ArgumentsMode::Preserve
        || settings.arguments.rules.contains_key(ITEM)
        || settings.breaks.rules.contains_key(ITEM)
        || settings.syntax.environment_arguments.contains_key(ENV)
        || settings.syntax.items.iter().any(|name| name == ITEM)
        || !source.contains(r"\tcbitem")
    {
        return Ok(plan);
    }
    let parsed = parsing.snapshot(source, true, true)?;
    let analysis = parsed.analysis(settings);
    if analysis.has_translation_risk()
        || analysis.declared_environments().contains(ENV)
        || analysis.declared_commands().contains(ITEM)
    {
        return Ok(plan);
    }
    let calls = PackageCalls {
        source,
        config,
        analysis: &analysis,
        protected: &parsed.protected,
    };
    let blocks = parsed.blocks.as_deref().expect("parsed structure");
    let mut lists = BTreeMap::<usize, Vec<&Block>>::new();
    let mut loaded = false;
    for (index, block) in blocks.iter().enumerate() {
        if !loaded
            && block.kind == BlockKind::Command
            && block.parent.is_none_or(|parent| {
                blocks[parent].kind == BlockKind::Environment && blocks[parent].name == "document"
            })
            && loads_raster(&calls, block)
        {
            loaded = true;
            plan.reads.push(0..block.end.end);
        }
        if !loaded {
            continue;
        }
        if let Some(children) = block.parent.and_then(|parent| lists.get_mut(&parent)) {
            children.push(block);
        }
        if block.kind == BlockKind::Environment && block.name == ENV && !block.end.is_empty() {
            lists.insert(index, Vec::new());
        }
    }
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    for (index, children) in lists {
        let owner = &blocks[index];
        let start = syntax::line_start(source, owner.begin.start);
        let prefix = &source[start..owner.begin.start];
        if !prefix.trim().is_empty() {
            continue;
        }
        let base = format!("{prefix}{}", settings.indent.unit("environment", ENV));
        let deeper = format!("{base}{}", settings.indent.unit("item", ITEM));
        if settings
            .indent
            .maximum
            .is_some_and(|max| column(&deeper, settings.indent.width.max(1)) > max)
        {
            continue;
        }
        let layout = ItemLayout {
            calls: &calls,
            base: &base,
            deeper: &deeper,
            newline,
        };
        plan.reads.push(start..owner.end.end);
        let mut items = children
            .iter()
            .enumerate()
            .filter(|(_, child)| child.kind == BlockKind::Command && child.name == ITEM)
            .peekable();
        while let Some((i, item)) = items.next() {
            let (next, limit) = items
                .peek()
                .map_or((children.len(), owner.body.end), |(j, block)| {
                    (*j, block.begin.start)
                });
            layout.item(item, limit, &children[i + 1..next], &mut plan.edits);
        }
    }
    Ok(plan)
}

// The three library bundles all include raster via the "many" style.
fn loads_raster(calls: &PackageCalls<'_, '_>, block: &Block) -> bool {
    let source = calls.source;
    let end = block.begin.end;
    let options = match block.name.as_str() {
        "tcbuselibrary" if calls.builtin(block.begin.start, "tcbuselibrary", "tcolorbox") => {
            environment_argument_range(source, end, source.len(), b'g')
        }
        "usepackage" | "RequirePackage" => {
            let Some(options) = environment_argument_range(source, end, source.len(), b'o') else {
                return false;
            };
            let Some(names) = environment_argument_range(source, options.end, source.len(), b'g')
            else {
                return false;
            };
            if !source[names.start + 1..names.end - 1]
                .split(',')
                .any(|name| name.trim() == "tcolorbox")
            {
                return false;
            }
            Some(options)
        }
        _ => None,
    };
    options.is_some_and(|range| {
        let libraries = &source[range.start + 1..range.end - 1];
        !libraries.contains(['{', '}', '%', '\\'])
            && libraries
                .split(',')
                .any(|name| matches!(name.trim(), "raster" | "many" | "most" | "all"))
    })
}

struct ItemLayout<'a, 's> {
    calls: &'a PackageCalls<'a, 's>,
    base: &'a str,
    deeper: &'a str,
    newline: &'a str,
}

impl ItemLayout<'_, '_> {
    fn item(&self, item: &Block, limit: usize, children: &[&Block], edits: &mut EditPlan<'static>) {
        let source = self.calls.source;
        let at = item.begin.start;
        let gap = source[..at].trim_end_matches([' ', '\t']).len();
        if (gap == at && !source[..at].ends_with('\n'))
            || syntax::is_escaped(source, gap)
            || !self.calls.builtin(at, ITEM, "tcolorbox")
            || syntax::overlaps(&(gap..item.begin.end), self.calls.protected)
        {
            return;
        }
        let end = item.begin.end;
        let open = trivia::skip_until(source, end, limit);
        let mut body = end;
        if open < limit && source.as_bytes()[open] == b'[' {
            let Some(close) = super::group_end(&source[..limit], open, self.calls.protected) else {
                return;
            };
            let options = open..close;
            if source[end..options.end].contains('%')
                || syntax::overlaps(&options, self.calls.protected)
            {
                return;
            }
            body = options.end;
            if self.expand(at, options, edits) {
                // Wrapping may have pushed the start of the text past a long header.
                let text = &source[body..limit];
                let rest = text.trim_start_matches([' ', '\t', '\r', '\n']);
                let space = &text[..text.len() - rest.len()];
                if space.matches('\n').count() == 1
                    && rest.starts_with(char::is_alphanumeric)
                    && !syntax::overlaps(&(body..body + space.len() + 1), self.calls.protected)
                {
                    edits.replace(body..body + space.len(), " ");
                    body += space.len();
                }
            }
        }
        if !source[..gap].ends_with('\n') {
            edits.replace(gap..at, format!("{}{}", self.newline, self.base));
        } else if &source[gap..at] != self.base {
            edits.replace(gap..at, self.base.to_owned());
        }
        let mut cursor = body;
        for child in children {
            if child.begin.start < cursor || child.end.end <= child.begin.end {
                continue;
            }
            self.continuations(cursor..child.begin.start.min(limit), edits);
            cursor = child.end.end.min(limit);
        }
        self.continuations(cursor..limit, edits);
    }

    fn continuations(&self, range: Range<usize>, edits: &mut EditPlan<'static>) {
        let source = self.calls.source;
        for (offset, _) in source[range.clone()].match_indices('\n') {
            let start = range.start + offset + 1;
            let tail = &source[start..range.end];
            let text = tail.trim_start_matches([' ', '\t']);
            let at = range.end - text.len();
            if text.is_empty()
                || text.starts_with(['%', '\r', '\n'])
                || &source[start..at] == self.deeper
                || syntax::overlaps(&(start..at + 1), self.calls.protected)
            {
                continue;
            }
            edits.replace(start..at, self.deeper.to_owned());
        }
    }

    fn expand(&self, at: usize, options: Range<usize>, edits: &mut EditPlan<'static>) -> bool {
        let source = self.calls.source;
        let config = &self.calls.config.config;
        let tab = config.indent.width.max(1);
        if !config.arguments.split_commas {
            return false;
        }
        if config.arguments.mode != ArgumentsMode::Expand {
            use crate::wrap::WrapMode;
            if !matches!(
                config.wrap.mode,
                WrapMode::Wrap | WrapMode::Stable | WrapMode::Rewrap
            ) || (!source[options.clone()].contains('\n')
                && column(self.base, tab) + column(&source[at..options.end], tab)
                    <= config.layout.columns)
            {
                return false;
            }
        }
        let body = options.start + 1..options.end - 1;
        let Some(parts) = punctuation(source, body.clone(), &[]) else {
            return false;
        };
        let mut start = body.start;
        let mut output = String::new();
        for end in parts
            .points
            .into_iter()
            .filter_map(|(pos, byte)| (byte == b',').then_some(pos))
            .chain([body.end])
        {
            let key = trim_region(source, start..end);
            if key.is_empty() {
                if end == body.end && !output.is_empty() {
                    break;
                }
                return false;
            }
            output.push_str(self.newline);
            output.push_str(self.deeper);
            output.push_str(&source[key]);
            if end < body.end {
                output.push(',');
            }
            start = end + 1;
        }
        output.push_str(self.newline);
        output.push_str(self.base);
        if source[body.clone()] != output {
            edits.replace(body, output);
        }
        true
    }
}
