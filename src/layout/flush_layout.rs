//! Source columns for explicit elastic gaps in ragged paragraphs.
use crate::{
    CompiledConfig, FormatError, edit_plan::RuleEdits, parse_context::ParseContext, syntax, wrap,
};
use std::ops::Range;

pub(super) fn enabled(config: &CompiledConfig, name: &str) -> bool {
    config
        .config
        .alignment
        .rules
        .get(name)
        .is_some_and(|r| r.enabled == Some(true) && r.delimiter.is_none() && r.row_break.is_none())
        && !config
            .config
            .alignment
            .environments
            .iter()
            .any(|e| e == name)
}
struct Row<'a> {
    start: usize,
    cells: Vec<&'a str>,
    markers: Vec<&'a str>,
    gaps: Vec<(Range<usize>, Range<usize>)>,
    ending: Option<Range<usize>>,
}
fn scan(line: &str, start: usize, last: bool, known: impl Fn(&str) -> bool) -> Option<Row<'_>> {
    let mut row = Row {
        start,
        cells: Vec::new(),
        markers: Vec::new(),
        gaps: Vec::new(),
        ending: None,
    };
    let mut pos = 0;
    let mut field = 0;
    if line.contains(['%', '$', '#', '&', '~']) {
        return None;
    }
    while pos < line.len() {
        match line.as_bytes()[pos] {
            b'{' => {
                let end = syntax::literal_group_end(line, pos)?;
                if line[pos..end].contains('\\') {
                    return None;
                }
                pos = end;
            }
            b'}' => return None,
            b'\\' => {
                let (name, end) = syntax::command_at(line, pos)?;
                if name == "\\" {
                    let suffix = &line[end..];
                    if !suffix.is_empty()
                        && !suffix
                            .strip_prefix('[')
                            .and_then(|s| s.strip_suffix(']'))
                            .is_some_and(crate::packages::tikz_diagrams::literal_dimension)
                    {
                        return None;
                    }
                    let trimmed = line[..pos].trim_end_matches([' ', '\t']).len();
                    if trimmed <= field {
                        return None;
                    }
                    row.cells.push(&line[field..trimmed]);
                    row.ending = Some(trimmed..pos);
                    break;
                }
                if matches!(
                    name,
                    "textbf"
                        | "textit"
                        | "emph"
                        | "texttt"
                        | "textrm"
                        | "textsf"
                        | "textsc"
                        | "textnormal"
                ) && known(name)
                {
                    pos = syntax::literal_group_end(line, end)?;
                    if line[end..pos].contains('\\') {
                        return None;
                    }
                    continue;
                }
                if name != "hfill" {
                    return None;
                }
                let left = line[..pos].trim_end_matches([' ', '\t']).len();
                if left <= field {
                    return None;
                }
                row.cells.push(&line[field..left]);
                let mut after = end;
                while let Some(("hfill", next)) = syntax::command_at(line, after) {
                    after = next;
                }
                let next = line.len() - line[after..].trim_start_matches([' ', '\t']).len();
                row.markers.push(&line[pos..after]);
                row.gaps.push((left..pos, after..next));
                pos = next;
                field = next;
            }
            _ => pos = line.ceil_char_boundary(pos + 1),
        }
    }
    if row.ending.is_none() {
        if !last || field >= line.len() {
            return None;
        }
        row.cells.push(&line[field..]);
    }
    Some(row)
}
fn align(group: &[Row<'_>], source: &str, edits: &mut RuleEdits, config: &CompiledConfig) {
    let Some(first) = group.first() else { return };
    if group.len() < 2 {
        return;
    }
    let tab = config.config.indent.width;
    let mut column = 0;
    let mut replacements = Vec::new();
    for i in 0..first.markers.len() {
        let width = |r: &Row<'_>| wrap::display_width(r.cells[i], column, tab);
        let stop = group
            .iter()
            .map(|r| width(r) + usize::from(!r.gaps[i].0.is_empty()))
            .max()
            .unwrap();
        let following = column + stop + first.markers[i].len();
        let right_align = i + 1 == first.markers.len();
        let right_width = |r: &Row<'_>| {
            if right_align {
                wrap::display_width(r.cells[i + 1], following + 1, tab)
            } else {
                0
            }
        };
        let right = group
            .iter()
            .map(|r| right_width(r) + usize::from(!r.gaps[i].1.is_empty()))
            .max()
            .unwrap();
        for r in group {
            for (gap, size) in [
                (&r.gaps[i].0, stop - width(r)),
                (&r.gaps[i].1, right - right_width(r)),
            ] {
                if gap.is_empty() && size > 0 {
                    return;
                }
                let span = r.start + gap.start..r.start + gap.end;
                if source[span.clone()].len() != size || source[span.clone()].contains('\t') {
                    replacements.push((span, size));
                }
            }
        }
        column = following + right;
        if column > config.config.wrap.columns {
            return;
        }
    }
    for (span, size) in replacements {
        edits.edits.replace(span, " ".repeat(size));
    }
}
pub(super) fn collect(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<RuleEdits, FormatError> {
    let parsed = parsing.snapshot(source, true, false)?;
    let analysis = parsed.analysis(&config.config);
    let envs = parsed.environment_ranges(&config.config)?;
    let mut edits = RuleEdits::default();
    for env in envs.iter().filter(|e| {
        matches!(e.name.as_str(), "flushleft" | "flushright") && enabled(config, &e.name)
    }) {
        if analysis.declared_commands().contains("hfill")
            || config.config.syntax.commands.contains_key("hfill")
            || analysis.declared_environments().contains(&env.name)
            || config
                .config
                .syntax
                .environment_arguments
                .contains_key(&env.name)
            || syntax::overlaps(&env.body, &parsed.protected)
            || envs.iter().any(|e| env.body.contains(&e.begin.start))
        {
            continue;
        }
        let tokens = parsed.tokens.as_deref().expect("flush layout tokens");
        let first = tokens.partition_point(|t| t.span.start < env.body.start);
        let mut depth = 0usize;
        if tokens[first..]
            .iter()
            .take_while(|t| t.span.start < env.body.end)
            .any(|t| {
                match t.kind {
                    syntax::TokenKind::OpenBrace => depth += 1,
                    syntax::TokenKind::CloseBrace => depth = depth.saturating_sub(1),
                    syntax::TokenKind::Newline if depth > 0 => return true,
                    _ => (),
                }
                false
            })
        {
            continue;
        }
        let mut group: Vec<Row<'_>> = Vec::new();
        let mut offset = env.body.start;
        let body = &source[env.body.clone()];
        let last_end = env.body.start + body.trim_end().len();
        let mut continuation = false;
        edits.reads.push(env.body.clone());
        for physical in body.split_inclusive('\n') {
            let line = physical.trim_end();
            let start = offset;
            offset += physical.len();
            let next = (!continuation)
                .then(|| {
                    scan(line, start, start + line.len() == last_end, |name| {
                        !analysis.declared_commands().contains(name)
                            && !config.config.syntax.commands.contains_key(name)
                    })
                })
                .flatten();
            if !line.trim_start().starts_with('%') {
                continuation = !line.is_empty()
                    && next.is_none()
                    && !line
                        .split('%')
                        .next()
                        .unwrap_or("")
                        .trim_end()
                        .ends_with(r"\\");
            }
            if next
                .as_ref()
                .is_none_or(|r| group.last().is_some_and(|last| last.markers != r.markers))
            {
                align(&group, source, &mut edits, config);
                group.clear();
            }
            if let Some(row) = next {
                if let Some(gap) = &row.ending {
                    let span = start + gap.start..start + gap.end;
                    if &source[span.clone()] != " " {
                        edits.edits.replace(span, " ");
                    }
                }
                group.push(row);
            }
        }
        align(&group, source, &mut edits, config);
    }
    Ok(edits)
}
