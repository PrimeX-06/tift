use crate::edit_plan::RuleEdits;
use crate::parse_context::ParseContext;
use crate::{CompiledConfig, FormatError, syntax};
use unicode_width::UnicodeWidthStr;

fn header(line: &str) -> Option<(&str, usize)> {
    let line = line.trim_start_matches([' ', '\t']);
    let start = if let Some(rest) = line.strip_prefix(r"\ex")
        && rest.starts_with([' ', '\t'])
    {
        line.len() - rest.trim_start_matches([' ', '\t']).len()
    } else {
        0
    };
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
pub fn compact_breaks(line: &str) -> Option<Vec<usize>> {
    let (command, count) = header(line).or_else(|| linguex_prefix(line))?;
    let mut cursor = line.len() - line.trim_start_matches([' ', '\t']).len()
        + command.trim_start_matches([' ', '\t']).len();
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

pub fn row_count(line: &str) -> Option<usize> {
    header(line)
        .or_else(|| linguex_prefix(line))
        .map(|(_, count)| count)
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

fn linguex_prefix(line: &str) -> Option<(&str, usize)> {
    let indent = line.len() - line.trim_start_matches([' ', '\t']).len();
    let (name, mut end) = syntax::command_at(line, indent)?;
    let rows = match name {
        "gll" => 2,
        "glll" => 3,
        "exg" | "ag" if line[end..].starts_with('.') => {
            end += 1;
            if line[end..].starts_with('[') {
                end = syntax::balanced_end(line, end, b'[', b']')?;
            }
            return line[end..]
                .starts_with([' ', '\t'])
                .then_some((&line[..end], 2));
        }
        _ => return None,
    };
    line[end..]
        .starts_with([' ', '\t'])
        .then_some((&line[..end], rows))
}

fn linguex_candidate(lines: &[&str], prefix: &str, count: usize) -> Option<String> {
    if lines.len() != count {
        return None;
    }
    let indent = &lines[0][..lines[0].len() - lines[0].trim_start_matches([' ', '\t']).len()];
    let mut rows = Vec::with_capacity(count);
    let mut widths = Vec::<usize>::new();
    for (i, &line) in lines.iter().enumerate() {
        let body = if i == 0 { &line[prefix.len()..] } else { line };
        let (words, end) = row(body)?;
        let tail = body[end..].trim();
        if !(tail.is_empty() || tail.starts_with('%'))
            || i > 0 && words.len() != widths.len()
            || i == 0 && words.is_empty()
        {
            return None;
        }
        if i == 0 {
            widths.resize(words.len(), 0);
        }
        for (width, word) in widths.iter_mut().zip(&words) {
            *width = (*width).max(word.width());
        }
        let suffix_start = body[..end - 2].trim_end_matches([' ', '\t']).len();
        rows.push((words, &body[suffix_start..]));
    }
    let mut output = String::new();
    for (i, (words, suffix)) in rows.into_iter().enumerate() {
        output.push_str(indent);
        if i == 0 {
            output.push_str(prefix.trim_start_matches([' ', '\t']));
        } else {
            output.extend(std::iter::repeat_n(' ', prefix.len() - indent.len()));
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

fn linguex_unshadowed(
    source: &str,
    start: usize,
    prefix: &str,
    model: &crate::source_model::SourceModel,
    declared: &std::collections::HashSet<String>,
    config: &CompiledConfig,
) -> bool {
    let prefix = prefix.trim_start_matches([' ', '\t']);
    let Some((name, _)) = syntax::command_at(prefix, 0) else {
        return false;
    };
    !declared.contains(name)
        && !config.config.syntax.commands.contains_key(name)
        && model
            .invocation_rule(start)
            .is_none_or(|rule| rule.origin == crate::source_model::RuleOrigin::Builtin)
        && source[start..]
            .trim_start_matches([' ', '\t'])
            .starts_with('\\')
}

fn line_terminators(line: &str) -> usize {
    let mut count = 0;
    let mut depth = 0usize;
    let mut position = 0;
    while position < line.len() {
        match line.as_bytes()[position] {
            b'%' => break,
            b'\\' if line[position..].starts_with(r"\\") => {
                if depth == 0 {
                    count += 1;
                }
                position += 2;
            }
            b'\\' => {
                position = syntax::command_at(line, position).map_or(position + 1, |(_, end)| end);
            }
            b'{' => {
                depth += 1;
                position += 1;
            }
            b'}' => {
                depth = depth.saturating_sub(1);
                position += 1;
            }
            _ => position = line.ceil_char_boundary(position + 1),
        }
    }
    count
}

fn linguex_block_end(lines: &[&str], count: usize) -> Option<usize> {
    let mut terminators = 0;
    for (i, line) in lines.iter().enumerate().take(count) {
        terminators += line_terminators(line);
        if terminators >= count {
            return Some(i + 1);
        }
    }
    None
}

pub(crate) fn linguex_opaque_ranges(
    source: &str,
    model: &crate::source_model::SourceModel,
    declared: &std::collections::HashSet<String>,
    config: &CompiledConfig,
) -> Vec<std::ops::Range<usize>> {
    let mut ranges = Vec::new();
    let mut offset = 0;
    let mut lines = source.split_inclusive('\n').peekable();
    while let Some(first) = lines.next() {
        let start = offset;
        offset += first.len();
        if !model.invocation_context_at(start).has_package("linguex") {
            continue;
        }
        let Some((prefix, count)) = linguex_prefix(first) else {
            continue;
        };
        if !linguex_unshadowed(source, start, prefix, model, declared, config) {
            continue;
        }
        let candidate: Vec<_> = std::iter::once(first)
            .chain(lines.clone())
            .take_while(|line| !line.is_empty())
            .take(count)
            .collect();
        let Some(block_lines) = linguex_block_end(&candidate, count) else {
            let end = start + candidate.iter().map(|line| line.len()).sum::<usize>();
            ranges.push(start..end);
            continue;
        };
        let end = start
            + candidate
                .iter()
                .take(block_lines)
                .map(|line| line.len())
                .sum::<usize>();
        ranges.push(start..end);
        for line in lines.by_ref().take(block_lines.saturating_sub(1)) {
            offset += line.len();
        }
    }
    ranges
}

pub fn sublist(name: &str) -> bool {
    matches!(
        name,
        "xlist" | "xlista" | "xlisti" | "xlistn" | "xlistA" | "xlistI"
    )
}
pub fn align(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<RuleEdits, FormatError> {
    let parsed = parsing.snapshot(source, true, false)?;
    let analysis = parsed.analysis(&config.config);
    let envs = parsed.environment_ranges(&config.config)?;
    let model = analysis.model();
    let mut edits = RuleEdits::default();
    let mut offset = 0;
    let mut lines = source.split_inclusive('\n');
    while let Some(first) = lines.next() {
        let start = offset;
        offset += first.len();
        let in_linguex = model.invocation_context_at(start).has_package("linguex");
        let linguex = in_linguex.then(|| linguex_prefix(first)).flatten();
        let in_exe = envs.iter().any(|env| {
            env.body.contains(&start)
                && (env.name == "exe"
                    || sublist(&env.name)
                        && envs.iter().any(|parent| {
                            parent.name == "exe" && parent.body.contains(&env.begin.start)
                        }))
                && !analysis.declared_environments().contains(&env.name)
        }) && !analysis.declared_environments().contains("exe");
        if !in_linguex && !in_exe {
            continue;
        }
        let Some((command, count)) = header(first).or(linguex) else {
            continue;
        };
        let name = command
            .rsplit('\\')
            .next()
            .unwrap_or(command)
            .trim_end_matches('.');
        if analysis.declared_commands().contains(name)
            || config.config.syntax.commands.contains_key(name)
            || in_linguex
                && !linguex_unshadowed(
                    source,
                    start,
                    linguex.map_or(command, |(prefix, _)| prefix),
                    model,
                    analysis.declared_commands(),
                    config,
                )
        {
            continue;
        }
        let candidate: Vec<_> = std::iter::once(first)
            .chain(lines.clone())
            .take(count)
            .collect();
        let prefix = linguex.map_or(command, |(prefix, _)| prefix);
        let end = start + candidate.iter().map(|s| s.len()).sum::<usize>();
        let range = start..end;
        if candidate.len() != count
            || syntax::overlaps(&range, &parsed.protected)
            || envs.iter().any(|child| {
                child.begin.start >= start && child.begin.start < end && child.end.end > start
            })
        {
            continue;
        }
        edits.reads.push(range.clone());
        if let Some(output) = if linguex.is_some() {
            linguex_candidate(&candidate, prefix, count)
        } else {
            align_rows(&candidate, command)
        } && output != source[range.clone()]
        {
            edits.edits.replace(range, output);
        }
    }
    Ok(edits)
}
