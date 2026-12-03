use super::layout;
use crate::edit_plan::EditPlan;
use crate::{CompiledConfig, FormatError, wrap};
use std::ops::Range;

pub(super) struct Candidate {
    entry: Range<usize>,
    left: String,
    right: String,
    indent: usize,
    left_width: usize,
    width: usize,
}

impl Candidate {
    pub(super) fn parse(
        source: &str,
        entry: Range<usize>,
        opening: usize,
        base: &str,
        config: &CompiledConfig,
    ) -> Option<Self> {
        let text = &source[entry.clone()];
        if text.contains('%') {
            return None;
        }
        let end = text.len() - 1;
        let (key, _) = text[opening..end].split_once('=')?;
        let start = layout::skip_whitespace(text, opening + key.len() + 1, end);
        if !matches!(text.as_bytes().get(start), Some(b'{' | b'"')) {
            return None;
        }
        let finish = layout::value_token_end(text, start, end).ok()?;
        let value = &text[start..finish];
        if value.contains(['\r', '\n']) {
            return None;
        }
        let comma = text[finish..end].trim();
        if !matches!(comma, "" | ",") {
            return None;
        }
        let left = format!("{}{}", &text[..opening], key.trim());
        let right = format!("= {value}{comma}{}", &text[end..]);
        let tab = config.config.indent.width.max(1);
        let indent = wrap::display_width(base, 0, tab);
        let left_width = wrap::display_width(&left, indent, tab);
        let offset = indent + left_width + 1;
        let width = offset + wrap::display_width(&right, offset, tab);
        (width <= config.config.wrap.columns && !right.contains('\t')).then_some(Self {
            entry,
            left,
            right,
            indent,
            left_width,
            width,
        })
    }
}

pub(super) fn render(
    source: String,
    entries: &[Candidate],
    limit: usize,
) -> Result<String, FormatError> {
    if entries.is_empty() {
        return Ok(source);
    }
    let mut edits = EditPlan::new();
    let groups = entries.chunk_by(|previous, next| {
        let gap = &source[previous.entry.end..next.entry.start];
        previous.indent == next.indent
            && gap.bytes().filter(|&c| c == b'\n').count() == 1
            && gap.trim().is_empty()
    });
    for group in groups {
        let widest = group
            .iter()
            .map(|entry| entry.left_width)
            .max()
            .unwrap_or(0);
        for entry in group {
            let pad = widest - entry.left_width;
            if entry.width + pad <= limit {
                edits.replace(
                    entry.entry.clone(),
                    format!("{}{}{}", entry.left, " ".repeat(pad + 1), entry.right),
                );
            }
        }
    }
    edits.apply_first_wins(&source)
}
