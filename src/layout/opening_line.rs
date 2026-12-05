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
        if matches!(gap.trim_matches([' ', '\t']), "\n" | "\r\n") {
            edits.replace(cursor..horizontal(source, cursor), "%");
        }
        cursor = next;
    }
    label_end(source, end)
        .filter(|label| !syntax::overlaps(&(end..*label), protected))
        .unwrap_or(end)
}
