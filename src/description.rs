//! Source alignment for the labelled items of each description environment.

use crate::parse_context::ParseContext;
use crate::syntax::{self, BlockKind, SharedBlock};
use crate::wrap::{LabelMode, display_width};
use crate::{CompiledConfig, FormatError};
use std::collections::BTreeMap;
use std::ops::Range;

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
        label_width: display_width(marker_text, 0, tab_width),
        gap,
        body_end: block.body.end,
    })
}

pub(crate) fn list_edits(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<crate::edit_plan::RuleEdits, FormatError> {
    let parsed = parsing.snapshot(source, false, true)?;
    let blocks = parsed.blocks.as_deref().expect("description list blocks");
    let tab_width = config.config.indent.width;
    let mut lists = BTreeMap::<usize, Vec<Item<'_>>>::new();
    let mut plan = crate::edit_plan::RuleEdits::default();
    let mut opaque = parsed.protected.clone();
    for block in blocks {
        if block.kind == BlockKind::Environment && block.name == "description" {
            let start = source[..block.begin.start]
                .rfind('\n')
                .map_or(0, |at| at + 1);
            plan.reads.push(start..block.end.end);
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
            && blocks[parent].name == "description"
            && let Some(item) = item(source, block, tab_width)
        {
            lists.entry(parent).or_default().push(item);
        }
    }
    let opaque = crate::code_layout::merged(opaque);
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let unit = config.config.indent.unit("item", "item");
    let mode = config.config.wrap.description_layout();
    let edits = &mut plan.edits;
    for items in lists.values() {
        let fits = |item: &Item<'_>| {
            item.label_width
                < config.config.wrap.columns.saturating_sub(display_width(
                    item.indent,
                    0,
                    tab_width,
                )) / 2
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
        for item in items {
            let mut hanging = if mode == LabelMode::Auto {
                match common {
                    Some(width) => format!("{}{}", item.indent, " ".repeat(width)),
                    None => format!("{}{}", item.indent, unit),
                }
            } else {
                format!("{}{}", item.indent, unit)
            };
            let mut use_common = fits(item);
            if mode == LabelMode::Auto
                && let Some(word) = source[item.gap.end..item.body_end]
                    .split_ascii_whitespace()
                    .next()
            {
                let start = display_width(&hanging, 0, tab_width);
                if start + display_width(word, start, tab_width) > config.config.wrap.columns {
                    hanging = format!("{}{}", item.indent, unit);
                    use_common = false;
                }
            }
            let gap = match mode {
                LabelMode::Inline => " ".to_owned(),
                LabelMode::Hanging => format!("{newline}{hanging}"),
                LabelMode::Auto if use_common && !source[item.gap.clone()].contains('\n') => {
                    " ".repeat(common.expect("short description label") - item.label_width)
                }
                LabelMode::Auto => format!("{newline}{hanging}"),
            };
            if gap != source[item.gap.clone()] {
                edits.replace(item.gap.clone(), gap);
            }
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
                        && !crate::wrap::allows_prose_start(text, &config.text)
                            .map_err(FormatError::Syntax)?)
                {
                    break;
                }
                if n > 0 && !syntax::is_protected(start, &opaque) && line[..pos - start] != hanging
                {
                    edits.replace(start..pos, hanging.clone());
                }
            }
        }
    }
    Ok(plan)
}
