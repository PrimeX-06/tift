//! Dependency matrices, qtree's space-delimited tree DSL and pie-chart data.
//! Package readers retain their token boundaries; explicit syntax and source
//! bindings are checked by the caller before using these literal defaults.

use std::collections::BTreeMap;
use std::ops::Range;

use crate::config::CommandRule;
use crate::syntax;
use crate::trivia;

pub const ALIGNMENT_ENVIRONMENTS: &[&str] = &["deptext"];

pub fn diagram_separator(header: &str) -> Option<&str> {
    let options = header.trim().strip_prefix('[')?.strip_suffix(']')?;
    let (_, value) = crate::packages::keys::definition_entries(options)
        .into_iter()
        .filter_map(|range| options[range].trim_end_matches(',').split_once('='))
        .filter(|(_, value)| !value.contains('%'))
        .rfind(|(key, _)| key.trim() == "ampersand replacement")?;
    let value = value.trim();
    let separator = value
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .unwrap_or(value)
        .trim();
    let (_, end) = syntax::command_at(separator, 0)?;
    (end == separator.len()).then_some(separator)
}

#[expect(
    clippy::too_many_lines,
    reason = "Diagram option spacing follows one delimiter-aware scan."
)]
pub fn option_spacing(
    source: &str,
    config: &crate::CompiledConfig,
    parsing: &mut crate::parse_context::ParseContext<'_>,
) -> Result<crate::edit_plan::RuleEdits, crate::FormatError> {
    let mut plan = crate::edit_plan::RuleEdits::default();
    let rules = &config.config.syntax;
    if !source.contains("tikzcd") || rules.environment_arguments.contains_key("tikzcd") {
        return Ok(plan);
    }
    let parsed = parsing.snapshot(source, true, true)?;
    let analysis = parsed.analysis(&config.config);
    if analysis.declared_environments().contains("tikzcd") {
        return Ok(plan);
    }
    let declared = analysis.declared_commands();
    let blocks = parsed.blocks.as_deref().expect("diagram blocks");
    for block in blocks {
        if block.kind != syntax::BlockKind::Environment || block.name != "tikzcd" {
            continue;
        }
        let text = &source[..block.body.end];
        let mut cursor = trivia::skip(text, block.body.start);
        let mut separator = None;
        if let Some(end) = syntax::balanced_end(text, cursor, b'[', b']') {
            separator = diagram_separator(&text[cursor..end]);
            cursor = end;
        }
        let mut cell_start = true;
        while cursor < text.len() {
            cursor = trivia::skip(text, cursor);
            if cursor == text.len() {
                break;
            }
            let ranges = &parsed.protected;
            if let Some(span) = ranges.get(ranges.partition_point(|r| r.end <= cursor))
                && span.start <= cursor
            {
                cursor = span.end;
                cell_start = false;
                continue;
            }
            let start = cursor;
            let node = cell_start && text[cursor..].starts_with("|[");
            cell_start = false;
            let open = match text.as_bytes()[cursor] {
                b'&' => {
                    cell_start = separator.is_none();
                    cursor += 1;
                    continue;
                }
                b'{' => {
                    cursor = syntax::balanced_end(text, cursor, b'{', b'}').unwrap_or(text.len());
                    continue;
                }
                b'|' if node => cursor + 1,
                b'\\' => {
                    let Some((name, end)) = syntax::command_at(text, cursor) else {
                        break;
                    };
                    cursor = end;
                    cell_start =
                        matches!(name, "\\" | "cr") || separator == Some(&text[start..end]);
                    if name == "begin"
                        && let Some(nested) = blocks.iter().find(|inner| {
                            inner.kind == syntax::BlockKind::Environment
                                && inner.begin.start == start
                        })
                    {
                        cursor = nested.end.end;
                        continue;
                    }
                    if name == "\\" {
                        let next = trivia::skip(text, end);
                        cursor = syntax::balanced_end(text, next, b'[', b']').unwrap_or(next);
                        continue;
                    }
                    if !matches!(name, "arrow" | "ar")
                        || declared.contains(name)
                        || rules.commands.contains_key(name)
                    {
                        continue;
                    }
                    trivia::skip(text, end)
                }
                _ => {
                    cursor += text[cursor..].chars().next().unwrap().len_utf8();
                    continue;
                }
            };
            let Some(end) = syntax::balanced_end(text, open, b'[', b']') else {
                cursor = open;
                continue;
            };
            cursor = end;
            if node {
                if text.as_bytes().get(end) != Some(&b'|') {
                    continue;
                }
                cursor += 1;
            }
            if !syntax::overlaps(&(start..cursor), ranges)
                && let Some(gaps) = diagram_option_gaps(text, open + 1..end - 1)
            {
                plan.reads.push(start..cursor);
                for gap in gaps {
                    plan.edits.replace(gap, " ");
                }
            }
        }
    }
    Ok(plan)
}

// Collect edits only after the entire list, including quoted labels, balances.
fn diagram_option_gaps(source: &str, body: Range<usize>) -> Option<Vec<Range<usize>>> {
    let text = &source[..body.end];
    let mut cursor = body.start;
    let mut quoted = false;
    let mut gaps = Vec::new();
    while cursor < text.len() {
        match text.as_bytes()[cursor] {
            b'\\' => cursor = syntax::command_at(text, cursor)?.1,
            b'%' => cursor = trivia::skip(text, cursor),
            b'{' => cursor = syntax::balanced_end(text, cursor, b'{', b'}')?,
            b'"' => {
                quoted = !quoted;
                cursor += 1;
            }
            b'[' if !quoted => cursor = syntax::balanced_end(text, cursor, b'[', b']')?,
            b'(' if !quoted => cursor = syntax::balanced_end(text, cursor, b'(', b')')?,
            b',' if !quoted => {
                let start = cursor + 1;
                let rest = text[start..].trim_start_matches([' ', '\t']);
                cursor = text.len() - rest.len();
                if !rest.is_empty()
                    && !rest.starts_with(['%', '\r', '\n', ','])
                    && &text[start..cursor] != " "
                {
                    gaps.push(start..cursor);
                }
            }
            _ => cursor += text[cursor..].chars().next()?.len_utf8(),
        }
    }
    (!quoted).then_some(gaps)
}

pub fn format_xy_matrices(
    source: &str,
    config: &crate::CompiledConfig,
    parsing: &mut crate::parse_context::ParseContext<'_>,
) -> Result<String, crate::FormatError> {
    let parsed = parsing.snapshot(source, true, false)?;
    let analysis = parsed.analysis(&config.config);
    if config.config.syntax.commands.contains_key("xymatrix")
        || analysis.declared_commands().contains("xymatrix")
    {
        return Ok(source.to_owned());
    }
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut edits = crate::edit_plan::EditPlan::new();
    for token in parsed.tokens.as_deref().expect("matrix tokens") {
        if token.kind != syntax::TokenKind::Command || &source[token.span.clone()] != r"\xymatrix" {
            continue;
        }
        let start = token.span.end;
        let Some(literal) = parsed
            .protected
            .get(parsed.protected.partition_point(|r| r.end <= start))
            .filter(|r| {
                r.start == start && syntax::balanced_end(source, start, b'{', b'}') == Some(r.end)
            })
        else {
            continue;
        };
        let Some(rendered) = render_matrix(
            source,
            token.span.start,
            literal.clone(),
            "xymatrix",
            newline,
            config,
        ) else {
            continue;
        };
        if rendered != source[literal.clone()] {
            edits.replace(literal.clone(), rendered);
        }
    }
    edits.apply_ordered(source)
}

pub fn render_matrix(
    source: &str,
    at: usize,
    literal: Range<usize>,
    name: &str,
    newline: &str,
    config: &crate::CompiledConfig,
) -> Option<String> {
    let settings = &config.config.alignment;
    let unit = config.config.indent.unit("environment", name);
    let body = &source[literal.start + 1..literal.end - 1];
    if config.config.syntax.may_translate_fragment(body) {
        return None;
    }
    let rows = xy_rows(body)?;
    let mut widths = vec![0; rows.iter().map(Vec::len).max().unwrap_or(0)];
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(crate::alignment::measure_width(cell, settings.width));
        }
    }
    let prefix = source[..at].rsplit('\n').next().unwrap_or("");
    let indent = &prefix[..prefix.len() - prefix.trim_start_matches([' ', '\t']).len()];
    let mut rendered = source[literal.start..=literal.start].to_owned();
    for (index, row) in rows.iter().enumerate() {
        rendered.push_str(newline);
        rendered.push_str(indent);
        rendered.push_str(&unit);
        for (col, cell) in row.iter().enumerate() {
            rendered.push_str(cell);
            if col + 1 < row.len() {
                let gap = widths[col] - crate::alignment::measure_width(cell, settings.width)
                    + if cell.is_empty() && col == 0 && widths[col] == 0 {
                        0
                    } else {
                        settings.spaces_before
                    };
                rendered.extend(std::iter::repeat_n(' ', gap));
                rendered.push('&');
                rendered.extend(std::iter::repeat_n(' ', settings.spaces_after));
            }
        }
        if index + 1 < rows.len() {
            rendered.extend(std::iter::repeat_n(' ', settings.spaces_before_row_break));
            rendered.push_str(r"\\");
        }
    }
    rendered.push_str(newline);
    rendered.push_str(indent);
    rendered.push_str(&source[literal.end - 1..literal.end]);
    Some(rendered)
}

fn xy_rows(body: &str) -> Option<Vec<Vec<&str>>> {
    if body.contains(['%', '#']) || body.contains("^^") {
        return None;
    }
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut start = 0;
    let mut cursor = 0;
    let cell = |text: &'_ str| {
        !text
            .trim_matches([' ', '\t', '\r', '\n'])
            .contains(['\r', '\n'])
    };
    while cursor < body.len() {
        match body.as_bytes()[cursor] {
            b'{' => {
                cursor = syntax::balanced_end(body, cursor, b'{', b'}')?;
                continue;
            }
            b'[' => {
                cursor = syntax::balanced_end(body, cursor, b'[', b']')?;
                continue;
            }
            b'\\' => {
                let (name, end) = syntax::command_at(body, cursor)?;
                if name != "\\" {
                    if !matches!(
                        name,
                        "ar" | "&" | "text" | "textbf" | "mathrm" | "mathbf" | "mathcal"
                    ) && !crate::math_layout::known_math_command(name)
                    {
                        return None;
                    }
                    cursor = end;
                    continue;
                }
            }
            b'&' => (),
            _ => {
                cursor += body[cursor..].chars().next()?.len_utf8();
                continue;
            }
        }
        let value = &body[start..cursor];
        if !cell(value) {
            return None;
        }
        row.push(value.trim_matches([' ', '\t', '\r', '\n']));
        if body.as_bytes()[cursor] == b'\\' {
            rows.push(std::mem::take(&mut row));
            cursor += 2;
        } else {
            cursor += 1;
        }
        start = cursor;
    }
    let value = &body[start..];
    if !cell(value) || value.trim().is_empty() && row.is_empty() {
        return None;
    }
    row.push(value.trim_matches([' ', '\t', '\r', '\n']));
    rows.push(row);
    (rows.len() > 1 && rows.iter().any(|row| row.len() > 1)).then_some(rows)
}

pub fn header_signature(name: &str) -> Option<&'static str> {
    match name {
        // tikz-dependency.sty:142,150; the collected matrix body follows O{}.
        "dependency" | "deptext" => Some("o"),
        _ => None,
    }
}

pub fn default_alignment_delimiter(name: &str) -> Option<&'static str> {
    (name == "deptext").then_some(r"\\&")
}

/// Styles can replace the matrix's ampersand command. Restrict automatic
/// alignment to literal spacing keys; explicit alignment rules remain useful
/// for custom styles and delimiters.
pub fn default_separator_safe(header: &str) -> bool {
    let header = header.trim();
    let header = header
        .strip_prefix('[')
        .and_then(|header| header.strip_suffix(']'))
        .unwrap_or(header);
    header.split(',').all(|option| {
        if trivia::skip(option, 0) == option.len() {
            return true;
        }
        let Some((key, value)) = option.split_once('=') else {
            return false;
        };
        matches!(key.trim(), "column sep" | "row sep") && literal_dimension(value)
    })
}

pub fn literal_dimension(value: &str) -> bool {
    let start = trivia::skip(value, 0);
    let value = if value.as_bytes().get(start) == Some(&b'{') {
        let Some(end) = syntax::balanced_end(value, start, b'{', b'}') else {
            return false;
        };
        if trivia::skip(value, end) != value.len() {
            return false;
        }
        &value[start + 1..end - 1]
    } else {
        value
    };
    let mut cursor = trivia::skip(value, 0);
    if matches!(value.as_bytes().get(cursor), Some(b'+' | b'-')) {
        cursor += 1;
    }
    let mut digits = 0;
    while value.as_bytes().get(cursor).is_some_and(u8::is_ascii_digit) {
        digits += 1;
        cursor += 1;
    }
    if value.as_bytes().get(cursor) == Some(&b'.') {
        cursor += 1;
        while value.as_bytes().get(cursor).is_some_and(u8::is_ascii_digit) {
            digits += 1;
            cursor += 1;
        }
    }
    cursor = trivia::skip(value, cursor);
    digits > 0
        && matches!(
            value.get(cursor..cursor + 2),
            Some("pt" | "pc" | "in" | "bp" | "cm" | "mm" | "dd" | "cc" | "sp" | "ex" | "em")
        )
        && trivia::skip(value, cursor + 2) == value.len()
}

/// Only picture constructors run `TikZ`'s command-shortcut installer. Plain
/// scopes retain the bindings of their enclosing picture.
pub fn reinstall_picture_commands(name: &str) -> bool {
    matches!(
        name,
        "tikzpicture" | "dependency" | "circuitikz" | "ganttchart"
    )
}

pub fn is_tikz_environment(name: &str) -> bool {
    name == "dependency"
}

pub fn is_box(name: &str) -> bool {
    header_signature(name).is_some()
}

pub fn is_non_prose(name: &str) -> bool {
    header_signature(name).is_some()
}

pub fn preserves_tight_whitespace(name: &str) -> bool {
    header_signature(name).is_some()
}

fn matrix_command(name: &str) -> bool {
    matches!(
        name,
        "xymatrix"
            | "xymatrix@"
            | "xymatrix@C"
            | "xymatrix@R"
            | "xymatrix@M"
            | "xymatrix@W"
            | "xymatrix@H"
            | "xymatrix@L"
    )
}

pub fn is_data_command(name: &str) -> bool {
    matrix_command(name)
        || matches!(
            name,
            "depstyle"
                | "depkeys"
                | "deproot"
                | "depedge"
                | "wordgroup"
                | "groupedge"
                | "Tree"
                | "pie"
                | "pgfpie@pie"
        )
}

pub(super) fn add_command_rules(commands: &mut BTreeMap<String, CommandRule>) {
    super::extend_commands(
        commands,
        &[
            // tikz-dependency.sty:139--251 (v1.1, installed TeX Live 2026).
            ("depstyle", 2, false),
            ("depkeys", 1, false),
            ("settgtlayer", 0, false),
            ("deproot", 2, true),
            ("depedge", 3, true),
            ("wordref", 2, false),
            ("rootref", 0, false),
            ("matrixref", 0, false),
            ("storelabelnode", 1, false),
            ("storefirstcorner", 1, false),
            ("storesecondcorner", 1, false),
            ("wordgroup", 4, true),
            ("groupedge", 4, true),
            // tikz-qtree.tex:41--76: the bracket is a required DSL delimiter.
            ("Tree", 0, true),
            // tikzlibrarypie.code.tex:220--226. The short `pie` alias exists
            // inside TikZ only; avoid adding that name to the global registry.
            ("pgfpie@pie", 1, true),
        ],
    );
}

/// qtree's final root label ends at a TeX space token, or at the semicolon of
/// a literal node. Braced label text shields both delimiters. Control-word
/// trailing whitespace and comment newlines do not produce TeX space tokens.
fn tree_label_end(source: &str, start: usize) -> Option<usize> {
    let mut cursor = trivia::skip(source, start);
    let node = syntax::command_at(source, cursor).is_some_and(|(name, _)| name == "node");
    while cursor < source.len() {
        match source.as_bytes()[cursor] {
            b'{' => cursor = syntax::balanced_end(source, cursor, b'{', b'}')?,
            b'\\' => {
                let (name, end) = syntax::command_at(source, cursor)?;
                cursor = end;
                if !node
                    && name
                        .bytes()
                        .all(|byte| byte.is_ascii_alphabetic() || byte == b'@')
                {
                    cursor = trivia::skip(source, cursor);
                }
            }
            b'%' => {
                cursor = source[cursor..]
                    .find('\n')
                    .map_or(source.len(), |offset| cursor + offset + 1);
            }
            b';' if node => return Some(cursor + 1),
            byte if !node && byte.is_ascii_whitespace() => return Some(cursor + 1),
            _ => cursor += source[cursor..].chars().next()?.len_utf8(),
        }
    }
    None
}

/// One borrowed range covers data read by each package. qtree's bracketed
/// subtree and pie's value/label list contain delayed drawing tokens. Keep
/// their physical whitespace intact. Dependency link labels remain available
/// for normal formatting after the protected options and numeric indices.
pub fn literal_data_range(
    source: &str,
    command_end: usize,
    name: &str,
    in_tikz: bool,
) -> Option<Range<usize>> {
    // Xy-pic reads spacing switches and the following alignment as one matrix.
    if matrix_command(name) {
        let start = trivia::skip(source, command_end);
        let brace = if name == "xymatrix" && source.as_bytes().get(start) != Some(&b'@') {
            start
        } else {
            start
                + source[start..].find(|c: char| {
                    !(c.is_ascii_alphanumeric() || "@=.+-!<>^".contains(c) || c == ' ' || c == '\t')
                })?
        };
        let end = syntax::balanced_end(source, brace, b'{', b'}')?;
        return Some(command_end..end);
    }
    if name == "Tree" {
        let start = trivia::skip(source, command_end);
        let mut end = syntax::balanced_end(source, start, b'[', b']')?;
        let after = trivia::skip(source, end);
        if source.as_bytes().get(after) == Some(&b'.') {
            end = tree_label_end(source, after + 1)?;
        }
        return Some(command_end..end);
    }
    if name == "pie" && !in_tikz {
        return None;
    }
    let (count, optional, content) = match name {
        "pie" | "pgfpie@pie" | "depkeys" => (1, name != "depkeys", false),
        "depstyle" => (2, false, false),
        "deproot" => (1, true, true),
        "depedge" => (2, true, true),
        "wordgroup" | "groupedge" => (4, true, false),
        _ => return None,
    };
    let mut end = if optional {
        syntax::arguments::optional_bracket_end(
            source,
            trivia::skip(source, command_end),
            command_end,
        )?
    } else {
        command_end
    };
    for _ in 0..count {
        end = syntax::arguments::simple_mandatory_end(source, trivia::skip(source, end), b"")?;
    }
    if content {
        syntax::arguments::simple_mandatory_end(source, trivia::skip(source, end), b"")?;
    }
    Some(command_end..end)
}
