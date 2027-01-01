//! Source alignment for explicit item labels in recognized lists.

use std::collections::BTreeMap;
use std::ops::Range;

use crate::edit_plan::{EditPlan, LayoutBatch, RuleEdits};
use crate::parse_context::ParseContext;
use crate::syntax::{self, BlockKind, SharedBlock};
use crate::wrap::{self, LabelMode};
use crate::{CompiledConfig, FormatError};

const NEXT_LINE: &str = "style=nextline";

pub fn list_candidates(source: &str, config: &CompiledConfig, batch: &LayoutBatch) -> bool {
    let lists = &config.config.lists;
    source.contains(r"\item")
        && source.contains('[')
        && (lists.labels != LabelMode::Inline
            || lists
                .rules
                .values()
                .any(|rule| rule.labels.is_some_and(|mode| mode != LabelMode::Inline))
            || source.contains(NEXT_LINE)
            || batch.may_form_word(source))
}

struct Item<'a> {
    indent: &'a str,
    label_width: usize,
    gap: Range<usize>,
    body_end: usize,
}

fn item<'a>(source: &'a str, block: &SharedBlock, tab_width: usize) -> Option<Item<'a>> {
    let marker = block.begin.start;
    let line = source[..marker].rsplit('\n').next()?;
    if !line.trim_matches([' ', '\t']).is_empty() {
        return None;
    }
    let tail = source.get(marker..block.body.end)?.strip_prefix(r"\item")?;
    let label = tail.trim_start_matches([' ', '\t']);
    let finish = syntax::balanced_end(label, 0, b'[', b']')?;
    let end = block.body.end - label.len() + finish;
    let marker_text = &source[marker..end];
    if marker_text.contains(['\n', '%']) {
        return None;
    }
    let rest = &source[end..block.body.end];
    let body = rest.trim_start_matches([' ', '\t', '\r', '\n']);
    let gap = end..block.body.end - body.len();
    if body.is_empty()
        || body.starts_with('%')
        || source[gap.clone()].bytes().filter(|b| *b == b'\n').count() > 1
    {
        return None;
    }
    Some(Item {
        indent: line,
        label_width: wrap::display_width(marker_text, 0, tab_width),
        gap,
        body_end: block.body.end,
    })
}

#[expect(
    clippy::too_many_lines,
    reason = "List label edits share list scope, protection, and indentation measurements."
)]
pub fn list_edits(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<RuleEdits, FormatError> {
    let parsed = parsing.snapshot(source, false, true)?;
    let blocks = parsed.blocks.as_deref().expect("list item blocks");
    let tab_width = config.config.indent.width;
    let mut lists = BTreeMap::<usize, (Vec<Item<'_>>, bool)>::new();
    let mut plan = RuleEdits::default();
    let mut opaque = parsed.protected.clone();
    let analysis = parsed.analysis(&config.config);
    if analysis.declared_commands().contains("item")
        || config.config.syntax.commands.contains_key("item")
        || config
            .config
            .protect
            .commands
            .iter()
            .any(|name| name == "item")
    {
        return Ok(plan);
    }
    for block in blocks {
        if matches!(
            block.kind,
            BlockKind::Group
                | BlockKind::NamedGroup
                | BlockKind::MandatoryArgument
                | BlockKind::OptionalArgument
                | BlockKind::Special
        ) && source[block.begin.start..block.end.end].contains('\n')
        {
            opaque.push(block.begin.start..block.end.end);
        }
        // The structural parser already resolves built-in, configured and inferred lists.
        if block.kind == BlockKind::Item
            && block.name == "item"
            && let Some(parent) = block.parent
            && blocks[parent].kind == BlockKind::Environment
            && let Some(item) = item(source, block, tab_width)
            && !syntax::overlaps(&(block.begin.start..item.gap.end), &parsed.protected)
        {
            let list = lists.entry(parent).or_insert_with(|| {
                let env = &blocks[parent];
                let start = syntax::line_start(source, env.begin.start);
                plan.reads.push(start..env.end.end);
                (Vec::new(), enumitem_nextline(source, env, &analysis))
            });
            list.0.push(item);
        }
    }
    let opaque = crate::code_layout::merged(opaque);
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let unit = config.config.indent.unit("item", "item");
    let settings = &config.config.lists;
    let edits = &mut plan.edits;
    let columns = config.config.layout.columns;
    for (parent, (items, nextline)) in lists {
        let mode = settings
            .rules
            .get(blocks[parent].name.as_str())
            .and_then(|rule| rule.labels)
            .unwrap_or(settings.labels);
        if mode == LabelMode::Inline && !nextline {
            continue;
        }
        let fits = |item: &Item<'_>| {
            let indent = wrap::display_width(item.indent, 0, tab_width);
            item.label_width < columns.saturating_sub(indent) / 2
        };
        let common = (mode == LabelMode::Auto && config.config.alignment.enabled)
            .then(|| {
                items
                    .iter()
                    .filter(|item| fits(item))
                    .map(|item| item.label_width + 1)
                    .max()
            })
            .flatten();
        for item in &items {
            let original_gap = &source[item.gap.clone()];
            let mut inline_width = (mode == LabelMode::Auto
                && !nextline
                && !original_gap.contains('\n')
                && fits(item))
            .then_some(common.unwrap_or(item.label_width + 1));
            let body_width = common.or(inline_width);
            let mut hanging = body_width.map_or_else(
                || format!("{}{}", item.indent, unit),
                |width| format!("{}{}", item.indent, " ".repeat(width)),
            );
            if body_width.is_some()
                && let Some(word) = source[item.gap.end..item.body_end]
                    .split_ascii_whitespace()
                    .next()
            {
                let start = wrap::display_width(&hanging, 0, tab_width);
                if start + wrap::display_width(word, start, tab_width) > columns {
                    hanging = format!("{}{}", item.indent, unit);
                    inline_width = None;
                }
            }
            let gap = inline_width.map_or_else(
                || format!("{newline}{hanging}"),
                |width| " ".repeat(width - item.label_width),
            );
            if gap != original_gap {
                edits.replace(item.gap.clone(), gap);
            }
            indent_body(source, item, config, &opaque, &hanging, edits)?;
        }
    }
    Ok(plan)
}

fn enumitem_nextline(
    source: &str,
    block: &SharedBlock,
    analysis: &crate::source_analysis::SourceAnalysis<'_>,
) -> bool {
    if !analysis
        .model()
        .invocation_context_at(block.begin.start)
        .has_package("enumitem")
    {
        return false;
    }
    let body = &source[block.body.clone()];
    let Some(first_item) = body.find(r"\item") else {
        return false;
    };
    let header = &body[..first_item];
    let mut cursor = 0;
    while let Some(relative) = header[cursor..].find('[') {
        let start = cursor + relative;
        let Some(end) = syntax::balanced_end(header, start, b'[', b']') else {
            return false;
        };
        let options = &header[start + 1..end - 1];
        if top_level_options(options).any(|option| option.trim() == NEXT_LINE) {
            return true;
        }
        cursor = end;
    }
    false
}

fn top_level_options(options: &str) -> impl Iterator<Item = &str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut braces = 0usize;
    for (at, byte) in options.bytes().enumerate() {
        match byte {
            b'{' => braces += 1,
            b'}' => braces = braces.saturating_sub(1),
            b',' if braces == 0 => {
                parts.push(&options[start..at]);
                start = at + 1;
            }
            b'%' => return parts.into_iter(),
            _ => {}
        }
    }
    parts.push(&options[start..]);
    parts.into_iter()
}

fn indent_body(
    source: &str,
    item: &Item<'_>,
    config: &CompiledConfig,
    opaque: &[Range<usize>],
    hanging: &str,
    edits: &mut EditPlan<'static>,
) -> Result<(), FormatError> {
    let mut cursor = item.gap.end;
    for (n, line) in source[cursor..item.body_end]
        .split_inclusive('\n')
        .enumerate()
    {
        let start = cursor;
        cursor += line.len();
        let text = line.trim_start_matches([' ', '\t']);
        let pos = cursor - text.len();
        if text.trim().is_empty()
            || text.starts_with('%')
            || text.starts_with(r"\begin")
            || (n > 0
                && !wrap::allows_prose_start(text, &config.text).map_err(FormatError::Syntax)?)
        {
            break;
        }
        if n > 0 && !syntax::is_protected(start, opaque) && &line[..pos - start] != hanging {
            edits.replace(start..pos, hanging.to_owned());
        }
    }
    Ok(())
}
