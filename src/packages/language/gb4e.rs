use crate::edit_plan::RuleEdits;
use crate::parse_context::ParseContext;
use crate::{CompiledConfig, FormatError, syntax};
use unicode_width::UnicodeWidthStr;

fn header(line: &str) -> Option<(&str, usize)> {
    let line = line.trim_start_matches([' ', '\t']);
    let mut start = 0;
    if let Some(rest) = line.strip_prefix(r"\ex")
        && rest.starts_with([' ', '\t'])
    {
        start = line.len() - rest.trim_start_matches([' ', '\t']).len();
    }
    let (name, end) = syntax::command_at(line, start)?;
    let rows = match name {
        "gll" => 2,
        "glll" => 3,
        _ => return None,
    };
    line[end..]
        .starts_with([' ', '\t'])
        .then_some((&line[..end], rows))
}

// A group is a single gloss word. Restrict its contents to literal text so
// that escaped delimiters, comments and active characters stay opaque.
fn row(line: &str) -> Option<(Vec<&str>, usize)> {
    let mut words = Vec::new();
    let mut cursor = 0;
    loop {
        cursor += line[cursor..].len() - line[cursor..].trim_start_matches([' ', '\t']).len();
        if line[cursor..].starts_with(r"\\") {
            return (!words.is_empty()).then_some((words, cursor + 2));
        }
        let start = cursor;
        if line[cursor..].starts_with('{') {
            cursor = syntax::literal_group_end(line, cursor)?;
            if line[start..cursor].contains(['\\', '%', '\n', '\r', '#', '$', '&', '^', '_', '~']) {
                return None;
            }
        } else {
            for c in line[cursor..].chars() {
                if !(c.is_alphanumeric() || matches!(c, '-' | '.' | '\'' | ',')) {
                    break;
                }
                cursor += c.len_utf8();
            }
        }
        if cursor == start || !line[cursor..].starts_with([' ', '\t', '\\']) {
            return None;
        }
        words.push(&line[start..cursor]);
    }
}

// A compact block may be split only after every row has parsed successfully.
pub(crate) fn compact_breaks(line: &str) -> Option<Vec<usize>> {
    let (command, count) = header(line)?;
    let mut cursor = line.len() - line.trim_start_matches([' ', '\t']).len() + command.len();
    let mut ends = Vec::new();
    let mut columns = None;
    for _ in 0..count {
        let (words, end) = row(&line[cursor..])?;
        if columns
            .replace(words.len())
            .is_some_and(|n| n != words.len())
        {
            return None;
        }
        cursor += end;
        ends.push(cursor);
    }
    let rest = line[cursor..].trim_start_matches([' ', '\t']);
    if !rest.trim().is_empty()
        && !rest.starts_with('%')
        && !syntax::command_at(rest, 0).is_some_and(|(n, _)| matches!(n, "glt" | "trans"))
    {
        return None;
    }
    Some(ends)
}

pub(crate) fn row_count(line: &str) -> Option<usize> {
    header(line).map(|(_, count)| count)
}

fn align_rows(lines: &[&str], command: &str) -> Option<String> {
    let indent = &lines[0][..lines[0].len() - lines[0].trim_start_matches([' ', '\t']).len()];
    let mut rows = Vec::new();
    let mut widths = Vec::<usize>::new();
    for (i, &line) in lines.iter().enumerate() {
        let body = if i == 0 {
            &line[indent.len() + command.len()..]
        } else {
            line
        };
        let (words, end) = row(body)?;
        let tail = body[end..].trim();
        if !(tail.is_empty() || tail.starts_with('%')) || i > 0 && words.len() != widths.len() {
            return None;
        }
        if i == 0 {
            widths.resize(words.len(), 0);
        }
        for (width, word) in widths.iter_mut().zip(&words) {
            *width = (*width).max(word.width());
        }
        rows.push((
            words,
            &body[body[..end - 2].trim_end_matches([' ', '\t']).len()..],
        ));
    }
    let mut output = String::new();
    for (i, (words, suffix)) in rows.into_iter().enumerate() {
        output.push_str(indent);
        if i == 0 {
            output.push_str(command);
        } else {
            output.extend(std::iter::repeat_n(' ', command.len()));
        }
        output.push(' ');
        for (col, word) in words.iter().enumerate() {
            output.push_str(word);
            if col + 1 < widths.len() {
                output.extend(std::iter::repeat_n(' ', widths[col] + 1 - word.width()));
            }
        }
        output.push_str(suffix);
    }
    Some(output)
}

pub(crate) fn sublist(name: &str) -> bool {
    matches!(
        name,
        "xlist" | "xlista" | "xlisti" | "xlistn" | "xlistA" | "xlistI"
    )
}
pub(crate) fn align(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<RuleEdits, FormatError> {
    let parsed = parsing.snapshot(source, true, false)?;
    let analysis = parsed.analysis(&config.config);
    let envs = parsed.environment_ranges(&config.config)?;
    let mut edits = RuleEdits::default();
    for env in envs
        .iter()
        .filter(|env| env.name == "exe" || sublist(&env.name))
    {
        if analysis.declared_environments().contains(&env.name)
            || analysis.declared_environments().contains("exe")
        {
            continue;
        }
        if sublist(&env.name)
            && !envs
                .iter()
                .any(|e| e.name == "exe" && e.body.contains(&env.begin.start))
        {
            continue;
        }
        let mut offset = env.body.start;
        let mut lines = source[env.body.clone()].split_inclusive('\n');
        while let Some(first) = lines.next() {
            let start = offset;
            offset += first.len();
            let Some((command, count)) = header(first) else {
                continue;
            };
            let name = command.rsplit('\\').next().unwrap_or(command);
            if analysis.declared_commands().contains(name)
                || config.config.syntax.commands.contains_key(name)
            {
                continue;
            }
            let candidate: Vec<_> = std::iter::once(first)
                .chain(lines.clone())
                .take(count)
                .collect();
            let end = start + candidate.iter().map(|s| s.len()).sum::<usize>();
            let range = start..end;
            if candidate.len() != count
                || syntax::overlaps(&range, &parsed.protected)
                || envs.iter().any(|child| {
                    child.begin.start >= env.body.start
                        && child.begin.start < end
                        && child.end.end > start
                })
            {
                continue;
            }
            edits.reads.push(range.clone());
            if let Some(output) = align_rows(&candidate, command)
                && output != source[range.clone()]
            {
                edits.edits.replace(range, output);
            }
        }
    }
    Ok(edits)
}
