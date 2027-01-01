//! Source columns for explicit elastic gaps in ragged paragraphs.
use crate::{
    CompiledConfig, FormatError, edit_plan::RuleEdits, parse_context::ParseContext, syntax, wrap,
};
use std::ops::Range;

const FILL_COMMANDS: [&str; 4] = ["hfill", "hfil", "dotfill", "hrulefill"];

pub(super) fn has_fill(source: &str) -> bool {
    [r"\hfil", r"\dotfill", r"\hrulefill"]
        .iter()
        .any(|marker| source.contains(marker))
}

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
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Flush,
    Item,
    Text,
}

struct Row<'a> {
    kind: Kind,
    start: usize,
    cells: Vec<&'a str>,
    markers: Vec<&'a str>,
    gaps: Vec<(Range<usize>, Range<usize>)>,
    ending: Option<Range<usize>>,
}
fn item_body(line: &str) -> Option<usize> {
    let indent = line.len() - line.trim_start().len();
    let ("item", end) = syntax::command_at(line, indent)? else {
        return None;
    };
    let skip = |at: usize| line.len() - line[at..].trim_start_matches([' ', '\t']).len();
    let mut body = skip(end);
    if let Some(rest) = line[body..].strip_prefix('<') {
        let (spec, _) = rest.split_once('>')?;
        if spec.trim().is_empty()
            || !spec
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b" \t-+.,|:@()".contains(&b))
        {
            return None;
        }
        body = skip(body + spec.len() + 2);
    }
    if line[body..].starts_with('[') {
        body = skip(syntax::balanced_end(line, body, b'[', b']')?);
    }
    Some(body)
}

fn text_wrapper(name: &str) -> bool {
    matches!(
        name,
        "textbf" | "textit" | "emph" | "texttt" | "textrm" | "textsf" | "textsc" | "textnormal"
    )
}

fn scan<'a>(
    line: &'a str,
    start: usize,
    kind: Kind,
    last: bool,
    math: &[Range<usize>],
    known: impl Fn(&str) -> bool,
) -> Option<Row<'a>> {
    let mut row = Row {
        kind,
        start,
        cells: Vec::new(),
        markers: Vec::new(),
        gaps: Vec::new(),
        ending: None,
    };
    let mut pos = if kind == Kind::Item {
        item_body(line)?
    } else {
        0
    };
    let body = pos;
    let mut field = 0;
    if line.contains(['%', '#', '&', '~']) {
        return None;
    }
    while pos < line.len() {
        match line.as_bytes()[pos] {
            b'$' => {
                let index = math
                    .binary_search_by_key(&(start + pos), |span| span.start)
                    .ok()?;
                pos = math[index].end - start;
                if pos > line.len() {
                    return None;
                }
            }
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
                if text_wrapper(name) && known(name) {
                    pos = syntax::literal_group_end(line, end)?;
                    if line[end..pos].contains('\\') {
                        return None;
                    }
                    continue;
                }
                if !FILL_COMMANDS.contains(&name)
                    || (kind == Kind::Flush && name != "hfill")
                    || !known(name)
                {
                    return None;
                }
                let left = line[..pos].trim_end_matches([' ', '\t']).len();
                if left <= field.max(body) {
                    return None;
                }
                row.cells.push(&line[field..left]);
                let mut after = end;
                while let Some((repeat, next)) = syntax::command_at(line, after) {
                    if repeat != name {
                        break;
                    }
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
        let marker_width = group.iter().map(|r| r.markers[i].len()).max().unwrap();
        let following = column + stop + marker_width;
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
                (
                    &r.gaps[i].1,
                    right - right_width(r) + marker_width - r.markers[i].len(),
                ),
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
        if column > config.config.layout.columns {
            return;
        }
    }
    if first.kind != Kind::Flush {
        for row in group {
            if let Some(ending) = &row.ending {
                let suffix = source[row.start + ending.start..]
                    .lines()
                    .next()
                    .unwrap_or_default();
                if column + wrap::display_width(suffix, column, tab) > config.config.layout.columns
                {
                    return;
                }
            }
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
                    scan(
                        line,
                        start,
                        Kind::Flush,
                        start + line.len() == last_end,
                        &[],
                        |name| {
                            !analysis.declared_commands().contains(name)
                                && !config.config.syntax.commands.contains_key(name)
                        },
                    )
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

fn environment_kind(
    name: &str,
    config: &CompiledConfig,
    analysis: &crate::source_analysis::SourceAnalysis<'_>,
    inferred: &[String],
) -> Option<Kind> {
    let settings = &config.config.syntax;

    if settings
        .list_environments
        .iter()
        .chain(inferred)
        .any(|list| list == name)
    {
        Some(Kind::Item)
    } else if matches!(
        name,
        "document" | "frame" | "minipage" | "center" | "quote" | "quotation"
    ) && !analysis.declared_environments().contains(name)
        && !settings.environment_arguments.contains_key(name)
    {
        Some(Kind::Text)
    } else {
        None
    }
}

pub(super) fn text_rows(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<RuleEdits, FormatError> {
    use syntax::TokenKind;

    let parsed = parsing.snapshot(source, true, false)?;
    let analysis = parsed.analysis(&config.config);
    let settings = &config.config.syntax;
    let known = |name: &str| {
        (!FILL_COMMANDS.contains(&name)
            || config
                .config
                .alignment
                .fill_commands
                .iter()
                .any(|s| s == name))
            && !analysis.declared_commands().contains(name)
            && !settings.commands.contains_key(name)
    };
    let inferred = if settings.infer_list_environments {
        analysis.inferred_lists(&config.syntax)
    } else {
        &[]
    };
    let math = crate::code_layout::math_ranges(source, &parsed.protected);
    let mut tokens = parsed
        .tokens
        .as_deref()
        .expect("fill layout tokens")
        .iter()
        .peekable();
    let mut environments = Vec::new();
    let mut depth = 0usize;
    let mut group: Vec<Row<'_>> = Vec::new();
    let mut edits = RuleEdits::default();
    let mut start = 0;
    for physical in source.split_inclusive('\n') {
        let line = physical.trim_end();
        let span = start..start + line.len();
        let kind = environments.last().copied().unwrap_or_else(|| {
            // A standalone fragment may contain only the body of a list.
            if line.trim_start().starts_with(r"\item") {
                Some(Kind::Item)
            } else {
                Some(Kind::Text)
            }
        });
        let mut eligible = depth == 0 && has_fill(line);
        // Do not treat lines in multi-line arguments or environment boundaries as records.
        while let Some(token) = tokens.next_if(|t| t.span.start < start + physical.len()) {
            match token.kind {
                TokenKind::OpenBrace => depth += 1,
                TokenKind::CloseBrace => depth = depth.saturating_sub(1),
                TokenKind::BeginEnvironment => {
                    let (name, _, _) = token.environment_at(source).expect("environment token");
                    environments.push(environment_kind(name, config, &analysis, inferred));
                    eligible = false;
                }
                TokenKind::EndEnvironment => {
                    environments.pop();
                    eligible = false;
                }
                _ => (),
            }
        }
        let next = kind
            .filter(|_| {
                eligible
                    && depth == 0
                    && !syntax::overlaps(&span, &parsed.protected)
                    && !syntax::is_protected(start, &math)
            })
            .and_then(|kind| {
                if kind == Kind::Item && !known("item") {
                    return None;
                }
                scan(
                    line,
                    start,
                    kind,
                    kind == Kind::Item || !group.is_empty(),
                    &math,
                    known,
                )
            })
            .filter(|row| {
                // A tight left boundary has no interword glue. Keep it as a group break.
                !row.markers.is_empty() && row.gaps.iter().all(|(left, _)| !left.is_empty())
            });
        if next.as_ref().is_none_or(|row| {
            group.last().is_some_and(|last| {
                last.kind != row.kind
                    || last.markers.len() != row.markers.len()
                    || last.kind == Kind::Text && last.ending.is_none()
            })
        }) {
            align(&group, source, &mut edits, config);
            group.clear();
        }
        if let Some(row) = next {
            edits.reads.push(span);
            group.push(row);
        }
        start += physical.len();
    }
    align(&group, source, &mut edits, config);
    Ok(edits)
}
