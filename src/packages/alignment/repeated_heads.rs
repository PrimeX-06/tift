use super::*;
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

pub(super) fn format(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut crate::parse_context::ParseContext<'_>,
) -> Result<String, FormatError> {
    let snapshot = parsing.snapshot(source, true, false)?;
    let analysis = snapshot.analysis(&config.config);
    let mut edits = crate::edit_plan::EditPlan::new();
    if analysis.declared_commands().contains("tablehead")
        || config.config.syntax.commands.contains_key("tablehead")
        || config
            .config
            .protect
            .commands
            .iter()
            .any(|name| name == "tablehead")
    {
        return Ok(source.into());
    }
    let tokens = snapshot.tokens.as_deref().expect("header tokens");
    let history = column_spec::declared_types(source, tokens, config);
    for token in tokens {
        if token.kind != TokenKind::Command || &source[token.span.clone()] != r"\tablehead" {
            continue;
        }
        let context = analysis.model().invocation_context_at(token.span.start);
        if !context.has_package("supertabular") || context.possibly_has_package("xtab") {
            continue;
        }
        let start = crate::trivia::skip(source, token.span.end);
        let Some(end) = syntax::balanced_end(source, start, b'{', b'}') else {
            continue;
        };
        let table = crate::trivia::skip(source, end);
        let Some((name, true, header)) = syntax::env_at(source, table) else {
            continue;
        };
        if !matches!(
            name,
            "supertabular" | "mpsupertabular" | "supertabular*" | "mpsupertabular*"
        ) || analysis.declared_environments().contains(name)
            || config
                .config
                .syntax
                .environment_arguments
                .contains_key(name)
        {
            continue;
        }
        let Some(rule) = config.alignment.rules.get(name).filter(|rule| {
            rule.settings.enabled
                && rule.settings.delimiter == "&"
                && rule.settings.row_break == DEFAULT_ROW_BREAK
        }) else {
            continue;
        };
        let args = crate::layout::signature_argument_ranges(
            source,
            header..source.len(),
            crate::package_tables::header_signature(name)
                .unwrap()
                .bytes(),
        );
        if args
            .iter()
            .filter(|arg| source.as_bytes()[arg.start] == b'{')
            .count()
            != if name.ends_with('*') { 2 } else { 1 }
        {
            continue;
        }
        let Some(arg) = args.last() else { continue };
        let preamble = &source[arg.clone()];
        let Some(spec) = preamble
            .strip_prefix('{')
            .and_then(|spec| spec.strip_suffix('}'))
        else {
            continue;
        };
        if !spec.bytes().all(|byte| b"lcr| ".contains(&byte)) {
            continue;
        }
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
            .then(|| column_spec::for_environment(name, &source[header..arg.end], declarations))
            .flatten();
        let newline = if source.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        let prefix = &source[syntax::line_start(source, token.span.start)..token.span.start];
        if !prefix.trim_matches([' ', '\t']).is_empty() {
            continue;
        }
        let unit = config.config.indent.unit("environment", name);
        let mut body = String::new();
        for line in &lines {
            body.push('\n');
            body.push_str(prefix);
            body.push_str(&unit);
            body.push_str(line);
        }
        let parsed = split_rows(&body, 0..body.len(), rule, &[], name, false, false)?;
        let aligned = format_rows(
            &body,
            parsed,
            rule,
            &[],
            &[],
            RowLayoutContext {
                nested_alignment: false,
                math_cells: None,
                joined_cells: &mut false,
                input: AlignmentInput::Indented,
                tab_width: config.config.indent.width,
                column_spec: columns.as_ref(),
                column_environment: Some(name),
                label_layout: None,
                declared_column_types: declarations,
                fold: None,
                protected: &[],
            },
        )?;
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
        if result != source[start..end] {
            edits.replace(start..end, result);
        }
    }
    edits.apply_ordered(source)
}
