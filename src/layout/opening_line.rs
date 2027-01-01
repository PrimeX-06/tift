use crate::edit_plan::EditPlan;
use crate::syntax;
use std::ops::Range;

fn horizontal(source: &str, pos: usize) -> usize {
    source.len() - source[pos..].trim_start_matches([' ', '\t']).len()
}

fn group_end(source: &str, start: usize) -> Option<usize> {
    let open = *source.as_bytes().get(start)?;
    let close = match open {
        b'{' => b'}',
        b'[' => b']',
        b'<' => b'>',
        _ => return None,
    };
    syntax::balanced_end(source, start, open, close)
}

pub(super) fn titled_header(
    source: &str,
    block: &super::Block,
    parsed: usize,
    config: &crate::Config,
) -> Option<usize> {
    let name = block.name.as_str();
    if !crate::packages::classes::preserves_opening_line(name)
        || name == "frame"
        || config.breaks.rules.contains_key(name)
        || config.breaks.categories.contains_key(block.kind.category())
    {
        return None;
    }
    let start = block.body.start;
    let end = start + source[start..block.body.end].find(['\r', '\n'])?;
    let line = &source[..end];
    let title = if parsed == start && line[start..].starts_with('{') {
        let after = group_end(line, start)?;
        if config.syntax.environment_arguments.contains_key(name) {
            return None;
        }
        after
    } else if parsed > start && parsed < end {
        parsed
    } else {
        return None;
    };
    let tail = line[horizontal(line, title)..].trim_end();
    let inner = tail
        .strip_prefix('（')
        .and_then(|text| text.strip_suffix('）'))
        .or_else(|| tail.strip_prefix('(')?.strip_suffix(')'))?;
    if inner.trim().is_empty() || inner.contains(['%', '\\', '{', '}', '(', ')', '（', '）']) {
        return None;
    }
    let header = &line[syntax::line_start(line, block.begin.start)..];
    (crate::wrap::display_width(header, 0, config.indent.width) <= config.layout.columns)
        .then_some(end)
}

pub(super) fn label_end(source: &str, pos: usize) -> Option<usize> {
    let ("label", end) = syntax::command_at(source, horizontal(source, pos))? else {
        return None;
    };
    syntax::balanced_end(source, horizontal(source, end), b'{', b'}')
}

fn argument_line(source: &str, first: usize) -> Option<(usize, bool)> {
    if !matches!(source.as_bytes().get(first), Some(b'{' | b'[')) {
        return None;
    }
    let line_end = source[first..]
        .find(['\r', '\n'])
        .map_or(source.len(), |n| first + n);
    let line = &source[..line_end];
    let mut end = first;
    let mut next = first;
    while matches!(line.as_bytes().get(next), Some(b'{' | b'[')) {
        let Some(group) = group_end(line, next) else {
            break;
        };
        end = group;
        next = horizontal(line, end);
    }
    if end == first {
        return None;
    }
    let candidate = label_end(line, end).unwrap_or(end);
    let tail = horizontal(source, candidate);
    let ends_line = matches!(source.as_bytes().get(tail), Some(b'\r' | b'\n' | b'%'));
    ends_line.then_some((candidate, candidate != end))
}

pub(super) fn wrap_arguments(
    source: &str,
    block: &super::Block,
    header: usize,
    config: &crate::Config,
    protected: &[Range<usize>],
    mut split: impl FnMut(usize),
) {
    let opening = &source[block.begin.start..header];
    let limit = config.layout.columns;
    let width = |text: &str| crate::wrap::display_width(text, 0, config.indent.width);
    if config.arguments.mode == crate::argument_layout::ArgumentsMode::Preserve
        || opening.contains(['\r', '\n', '%'])
        || width(opening) <= limit
        || syntax::overlaps(&(block.body.start..header), protected)
    {
        return;
    }
    let mut cursor = block.body.start;
    let mut column = width(&source[block.begin.start..cursor]);
    let continuation = width(&config.indent.unit("environment", &block.name));
    while cursor < header {
        let Some(end) = group_end(&source[..header], cursor) else {
            return;
        };
        let argument = width(&source[cursor..end]);
        if column + argument > limit {
            split(cursor);
            column = continuation;
        }
        column += argument;
        cursor = end;
    }
}

pub(super) fn inline_groups(
    source: &str,
    body: Range<usize>,
    protected: &[Range<usize>],
    require_label: bool,
) -> Option<usize> {
    let source = &source[..body.end];
    let mut start = horizontal(source, body.start);
    if !source[start..].starts_with('{') {
        return None;
    }
    loop {
        let end = group_end(source, start)?;
        if syntax::overlaps(&(start..end), protected) {
            return None;
        }
        let next = horizontal(source, end);
        match source.as_bytes().get(next)? {
            b'{' => start = next,
            b'\n' | b'\r' | b'%' | b'[' | b'(' => return None,
            _ if require_label && label_end(source, start + 1) != Some(end - 1) => return None,
            _ => return Some(end),
        }
    }
}

pub(super) fn boundary(
    source: &str,
    body: Range<usize>,
    parsed: usize,
    infer: bool,
    protected: &[Range<usize>],
    edits: &mut EditPlan<'_>,
) -> usize {
    let source = &source[..body.end];
    let Some(first) = crate::trivia::header_trivia_end(source, body.start, body.end) else {
        return parsed;
    };
    if syntax::is_protected(first, protected) {
        return parsed;
    }
    let mut end = parsed;
    if infer {
        let mut start = if parsed > first && source.as_bytes()[first] == b'<' {
            horizontal(source, parsed)
        } else {
            first
        };
        while let Some((candidate, labeled)) = argument_line(source, start) {
            end = end.max(candidate);
            if labeled {
                break;
            }
            let Some(next) = crate::trivia::header_trivia_end(source, candidate, body.end) else {
                break;
            };
            start = next;
        }
    }
    if syntax::overlaps(&(body.start..end), protected) {
        return parsed;
    }
    let mut cursor = body.start;
    while cursor < end {
        let start = crate::trivia::skip_until(source, cursor, end);
        let Some(next) = group_end(&source[..end], start) else {
            break;
        };
        let gap = &source[cursor..start];
        let standalone_option = start == first && next == end && source[start..].starts_with('[');
        if !standalone_option && matches!(gap.trim_matches([' ', '\t']), "\n" | "\r\n") {
            edits.replace(cursor..horizontal(source, cursor), "%");
        }
        cursor = next;
    }
    label_end(source, end)
        .filter(|label| !syntax::overlaps(&(end..*label), protected))
        .unwrap_or(end)
}
