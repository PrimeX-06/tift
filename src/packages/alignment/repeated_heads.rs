use super::{
    AlignmentInput, CompiledConfig, DEFAULT_ROW_BREAK, FormatError, Justification,
    RowLayoutContext, column_spec, row_scanner,
};
use crate::syntax::{self, TokenKind};

fn rows(body: &str, columns: usize) -> Option<Vec<&str>> {
    let mut lines = Vec::new();
    let mut data_rows = 0;
    let mut tail = body;
    loop {
        let trimmed = tail.trim_start_matches([' ', '\t', '\r', '\n']);
        if tail[..tail.len() - trimmed.len()]
            .bytes()
            .filter(|&byte| byte == b'\n')
            .count()
            > 1
        {
            return None;
        }
        tail = trimmed;
        if let Some(after) = tail
            .strip_prefix("%\n")
            .or_else(|| tail.strip_prefix("%\r\n"))
        {
            tail = after;
            continue;
        }
        if tail.is_empty() {
            break;
        }
        if syntax::command_at(tail, 0).is_some_and(|(name, _)| name == "hline") {
            lines.push(r"\hline");
            tail = &tail[r"\hline".len()..];
            continue;
        }
        let separator = tail.find(r"\\")?;
        let cells = &tail[..separator];
        if cells.contains(['\\', '{', '}', '%', '#', '$', '^', '~', '_', '\r', '\n'])
            || cells.split('&').count() != columns
        {
            return None;
        }
        let mut end = separator + 2;
        let after = tail[end..].trim_start_matches([' ', '\t']);
        if after.starts_with('[') {
            let close = after.find(']')?;
            let dimension = &after[1..close];
            if dimension.is_empty()
                || !dimension
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"+-. ".contains(&byte))
            {
                return None;
            }
            end = tail.len() - after.len() + close + 1;
        } else if after.starts_with('*') {
            return None;
        }
        lines.push(&tail[..end]);
        data_rows += 1;
        tail = &tail[end..];
    }
    (data_rows >= 2).then_some(lines)
}

const MARKERS: [&str; 4] = [
    r"\tablehead",
    r"\tablefirsthead",
    r"\tabletail",
    r"\tablelasttail",
];
pub(super) fn candidate(source: &str) -> bool {
    MARKERS.iter().any(|name| source.contains(name))
}
#[expect(
    clippy::too_many_lines,
    reason = "Repeated header matching and rendering share the same row offsets."
)]
pub(super) fn format(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut crate::parse_context::ParseContext<'_>,
) -> Result<String, FormatError> {
    let snapshot = parsing.snapshot(source, true, false)?;
    let analysis = snapshot.analysis(&config.config);
    let mut edits = crate::edit_plan::EditPlan::new();
    let tokens = snapshot.tokens.as_deref().expect("header tokens");
    let history = column_spec::declared_types(source, tokens, config);
    let mut next_marker = None;
    for token in tokens {
        let marker = &source[token.span.clone()];
        if token.kind != TokenKind::Command || !MARKERS.contains(&marker) {
            continue;
        }
        let cmd = &marker[1..];
        if analysis.declared_commands().contains(cmd)
            || config.config.syntax.commands.contains_key(cmd)
            || config.config.protect.commands.iter().any(|n| n == cmd)
        {
            continue;
        }
        let context = analysis.model().invocation_context_at(token.span.start);
        let xtab = context.has_package("xtab") && !context.possibly_has_package("supertabular");
        if !xtab && (!context.has_package("supertabular") || context.possibly_has_package("xtab")) {
            continue;
        }
        let start = crate::trivia::skip(source, token.span.end);
        let Some(end) = syntax::balanced_end(source, start, b'{', b'}') else {
            continue;
        };
        let next = crate::trivia::skip(source, end);
        // Only the immediate successor in a scanned chain shares its table.
        // A marker inside an argument must perform its own lookahead.
        let table = match next_marker {
            Some((at, table)) if at == token.span.start => table,
            _ => following_table(source, next, &analysis, config),
        };
        next_marker = (next < table).then_some((next, table));
        let Some((name, header, rule)) = supertabular_rule(source, table, config, &analysis) else {
            continue;
        };
        if xtab != name.contains("xtabular")
            || analysis.model().document().translation_in(start..end)
        {
            continue;
        }
        let Some((spec, preamble_end)) = simple_preamble(source, header, name) else {
            continue;
        };
        let count = spec.bytes().filter(|byte| b"lcr".contains(byte)).count();
        let Some(lines) = rows(&source[start + 1..end - 1], count).filter(|_| count >= 2) else {
            continue;
        };
        let declarations = history.at(table);
        if spec
            .bytes()
            .any(|column| declarations.overrides_column(column))
        {
            continue;
        }
        if lines.contains(&r"\hline")
            && (analysis.declared_commands().contains("hline")
                || config.config.syntax.commands.contains_key("hline"))
        {
            continue;
        }
        let columns = (rule.settings.justification == Justification::Columns)
            .then(|| {
                column_spec::for_environment(name, &source[header..preamble_end], declarations)
            })
            .flatten();
        let prefix = &source[syntax::line_start(source, token.span.start)..token.span.start];
        if !prefix.trim_matches([' ', '\t']).is_empty() {
            continue;
        }
        let unit = config.config.indent.unit("environment", name);
        let body = indented_header(&lines, prefix, &unit);
        let parsed = row_scanner::split_rows(&body, 0..body.len(), rule, &[], name, false, false)?;
        let aligned = super::format_rows(
            &body,
            parsed,
            rule,
            &[],
            &[],
            &mut RowLayoutContext {
                layout_columns: config.config.layout.columns,
                bracket_columns: None,
                characters: None,
                numeric_matrix: false,
                condition_limit: None,
                multirow: None,
                selected: None,
                nested_alignment: false,
                math_cells: None,
                joined_cells: &mut false,
                input: AlignmentInput::Indented,
                tab_width: config.config.indent.width,
                column_spec: columns.as_ref(),
                wrap_columns: None,
                column_environment: Some(name),
                label_layout: None,
                declared_column_types: declarations,
                fold: None,
                protected: &[],
            },
        )?;
        let result = render_head(
            &super::edited_source(&body, 0..body.len(), &aligned),
            prefix,
            source,
        );
        if result != source[start..end] {
            edits.replace(start..end, result);
        }
    }
    edits.apply_ordered(source)
}

fn indented_header(lines: &[&str], prefix: &str, unit: &str) -> String {
    let mut body = String::new();
    for line in lines {
        body.push('\n');
        body.push_str(prefix);
        body.push_str(unit);
        body.push_str(line);
    }
    body
}

fn following_table(
    source: &str,
    mut table: usize,
    analysis: &crate::source_analysis::SourceAnalysis<'_>,
    config: &CompiledConfig,
) -> usize {
    while let Some((next, cursor)) = syntax::command_at(source, table) {
        if !MARKERS.contains(&&source[table..cursor])
            || analysis.declared_commands().contains(next)
            || config.config.syntax.commands.contains_key(next)
        {
            break;
        }
        let Some(finish) =
            syntax::balanced_end(source, crate::trivia::skip(source, cursor), b'{', b'}')
        else {
            break;
        };
        table = crate::trivia::skip(source, finish);
    }
    table
}

fn simple_preamble<'a>(source: &'a str, header: usize, name: &str) -> Option<(&'a str, usize)> {
    let args = crate::layout::signature_argument_ranges(
        source,
        header..source.len(),
        crate::packages::tables::header_signature(name)?.bytes(),
    );
    if args
        .iter()
        .filter(|arg| source.as_bytes()[arg.start] == b'{')
        .count()
        != if name.ends_with('*') { 2 } else { 1 }
    {
        return None;
    }
    let arg = args.last()?;
    let preamble = &source[arg.clone()];
    let spec = preamble.strip_prefix('{')?.strip_suffix('}')?;
    if !spec.bytes().all(|byte| b"lcr| ".contains(&byte)) {
        return None;
    }
    Some((spec, arg.end))
}

fn render_head(aligned: &str, prefix: &str, source: &str) -> String {
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut result = String::from("{%");
    for line in aligned.trim_start_matches('\n').lines() {
        result.push_str(newline);
        result.push_str(line);
        if line.trim() != r"\hline" {
            result.push('%');
        }
    }
    result.push_str(newline);
    result.push_str(prefix);
    result.push('}');
    result
}

fn supertabular_rule<'s, 'c>(
    source: &'s str,
    table: usize,
    config: &'c CompiledConfig,
    analysis: &crate::source_analysis::SourceAnalysis<'_>,
) -> Option<(&'s str, usize, &'c super::CompiledRule)> {
    let (name, true, header) = syntax::env_at(source, table)? else {
        return None;
    };
    if !matches!(
        name,
        "xtabular"
            | "mpxtabular"
            | "xtabular*"
            | "mpxtabular*"
            | "supertabular"
            | "mpsupertabular"
            | "supertabular*"
            | "mpsupertabular*"
    ) || analysis.declared_environments().contains(name)
        || config
            .config
            .syntax
            .environment_arguments
            .contains_key(name)
    {
        return None;
    }
    let rule = config.alignment.rules.get(name).filter(|rule| {
        rule.settings.enabled
            && rule.settings.delimiter == "&"
            && rule.settings.row_break == DEFAULT_ROW_BREAK
    })?;
    Some((name, header, rule))
}
