//! Source alignment for the labelled items of each description environment.

use std::collections::BTreeMap;
use std::ops::Range;

use crate::edit_plan::{EditPlan, RuleEdits};
use crate::parse_context::ParseContext;
use crate::syntax::{self, BlockKind, SharedBlock};
use crate::wrap::{self, LabelMode};
use crate::{CompiledConfig, FormatError};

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
    let blocks = parsed.blocks.as_deref().expect("description list blocks");
    let tab_width = config.config.indent.width;
    let mut lists = BTreeMap::<usize, (Vec<Item<'_>>, bool)>::new();
    let mut plan = RuleEdits::default();
    let mut opaque = parsed.protected.clone();
    let analysis = parsed.analysis(&config.config);
    let supported = |block: &SharedBlock| supported_list(block, &analysis, config);
    for (block_index, block) in blocks.iter().enumerate() {
        if block.kind == BlockKind::Environment && supported(block) {
            let start = source[..block.begin.start]
                .rfind('\n')
                .map_or(0, |at| at + 1);
            plan.reads.push(start..block.end.end);
            if enumitem_nextline(source, block, &analysis) {
                lists.entry(block_index).or_default().1 = true;
            }
        }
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
        if block.kind == BlockKind::Item
            && block.name == "item"
            && let Some(parent) = block.parent
            && blocks[parent].kind == BlockKind::Environment
            && supported(&blocks[parent])
            && let Some(item) = item(source, block, tab_width)
        {
            lists.entry(parent).or_default().0.push(item);
        }
    }
    let opaque = crate::code_layout::merged(opaque);
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let unit = config.config.indent.unit("item", "item");
    let mode = config.config.wrap.description_mode;
    let edits = &mut plan.edits;
    let columns = config.config.wrap.columns;
    for (items, nextline) in lists.values() {
        let fits = |item: &Item<'_>| {
            let indent = wrap::display_width(item.indent, 0, tab_width);
            item.label_width < columns.saturating_sub(indent) / 2
        };
        let common = (mode == LabelMode::Auto)
            .then(|| {
                items
                    .iter()
                    .filter(|item| fits(item))
                    .map(|item| item.label_width + 1)
                    .max()
            })
            .flatten();
        if mode == LabelMode::Inline && !nextline {
            continue;
        }
        for item in items {
            let mut hanging = common.map_or_else(
                || format!("{}{}", item.indent, unit),
                |width| format!("{}{}", item.indent, " ".repeat(width)),
            );
            let mut inline_width = common.filter(|_| fits(item));
            if mode == LabelMode::Auto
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
            let original_gap = &source[item.gap.clone()];
            let gap = if *nextline {
                format!("{newline}{hanging}")
            } else {
                match (mode, inline_width) {
                    (LabelMode::Inline, _) => " ".to_owned(),
                    (LabelMode::Auto, Some(width)) if !original_gap.contains('\n') => {
                        " ".repeat(width - item.label_width)
                    }
                    (LabelMode::Hanging | LabelMode::Auto, _) => format!("{newline}{hanging}"),
                }
            };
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
        if top_level_options(options).any(|option| option.trim() == "style=nextline") {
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

fn supported_list(
    block: &SharedBlock,
    analysis: &crate::source_analysis::SourceAnalysis<'_>,
    config: &CompiledConfig,
) -> bool {
    block.name == "description"
        || (matches!(block.name.as_str(), "compactdesc" | "asparadesc")
            && !analysis
                .declared_environments()
                .contains(block.name.as_str())
            && !config
                .config
                .syntax
                .environment_arguments
                .contains_key(block.name.as_str())
            && analysis
                .model()
                .invocation_context_at(block.begin.start)
                .has_package("paralist"))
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
