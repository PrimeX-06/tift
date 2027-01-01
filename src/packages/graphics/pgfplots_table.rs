//! Source columns for the whitespace-separated records of a literal plot table.

use unicode_width::UnicodeWidthStr;

use crate::edit_plan::RuleEdits;
use crate::parse_context::ParseContext;
use crate::source_analysis::SourceAnalysis;
use crate::source_model::{RuleMeaning, RuleOrigin};
use crate::{CompiledConfig, FormatError, syntax};
use std::ops::Range;

fn slash_rows(options: &str) -> Option<bool> {
    let mut slash = false;
    for option in crate::alignment::comma_parts(options)? {
        let (key, value) = option.split_once('=').unwrap_or((option, ""));
        let value = value.trim();
        let value = value
            .strip_prefix('{')
            .and_then(|v| v.strip_suffix('}'))
            .unwrap_or(value);
        let key = key.trim().trim_start_matches("/pgfplots/table/");
        match key {
            "row sep" => {
                slash = match value {
                    "newline" => false,
                    r"\\" | "crcr" => true,
                    _ => return None,
                }
            }
            "col sep" if value == "space" => (),
            "format" if value == "inline" || value == "auto" => (),
            "" | "x" | "y" | "z" | "meta" | "x index" | "y index" | "z index" | "meta index"
            | "x expr" | "y expr" | "z expr" | "meta expr" | "header" => (),
            // Other table readers and custom styles may assign meaning to spaces.
            _ => return None,
        }
    }
    Some(slash)
}

fn cells(row: &str) -> Option<Vec<&str>> {
    let mut result = Vec::new();
    let mut pos = 0;
    while pos < row.len() {
        let start = pos;
        match row.as_bytes()[pos] {
            b'{' => pos = syntax::balanced_end(row, pos, b'{', b'}')?,
            b' ' | b'\r' | b'\n' | b'\t' => {
                pos += 1;
                continue;
            }
            _ => {
                let len = row[pos..]
                    .find(|c: char| c.is_ascii_whitespace())
                    .unwrap_or(row.len() - pos);
                if len == 0
                    || row[pos..pos + len].contains(['{', '}', '\\', ',', ';', ':', '&', '~', '^'])
                {
                    return None;
                }
                pos += len;
            }
        }
        if row
            .as_bytes()
            .get(pos)
            .is_some_and(|c| !c.is_ascii_whitespace())
        {
            return None;
        }
        result.push(&row[start..pos]);
    }
    Some(result)
}

fn measure_fields(widths: &mut Vec<usize>, fields: &[&str]) -> Option<()> {
    if widths.is_empty() {
        widths.resize(fields.len(), 0);
    }
    if widths.len() != fields.len() {
        return None;
    }
    for (width, field) in widths.iter_mut().zip(fields) {
        *width = (*width).max(UnicodeWidthStr::width(*field));
    }
    Some(())
}

fn write_fields(output: &mut String, fields: &[&str], widths: &[usize]) {
    for (column, field) in fields.iter().enumerate() {
        output.push_str(field);
        if column + 1 < fields.len() {
            output.extend(std::iter::repeat_n(
                ' ',
                widths[column] - UnicodeWidthStr::width(*field) + 1,
            ));
        }
    }
}

fn render(data: &str, slash: bool, base: &str, unit: &str, newline: &str) -> Option<String> {
    if data.contains(['%', '#'])
        || data
            .lines()
            .any(|line| line.trim_start_matches([' ', '\t']).contains('\t'))
    {
        return None;
    }
    let data = data.trim_matches([' ', '\t', '\r', '\n']);
    let sep = if slash { r"\\" } else { "\n" };
    let final_separator = slash && data.ends_with(sep);
    let mut rows = Vec::new();
    let mut widths = Vec::new();
    for row in data.split_terminator(sep) {
        let fields = cells(row)?;
        if !fields.is_empty() {
            measure_fields(&mut widths, &fields)?;
        }
        rows.push(fields);
    }
    if widths.len() < 2 || rows.len() < 2 {
        return None;
    }
    let mut output = String::new();
    for (index, row) in rows.iter().enumerate() {
        output.push_str(newline);
        if row.is_empty() && !slash {
            continue;
        }
        output.push_str(base);
        output.push_str(unit);
        write_fields(&mut output, row, &widths);
        if slash && (index + 1 < rows.len() || final_separator) {
            output.push_str(r"\\");
        }
    }
    output.push_str(newline);
    output.push_str(base);
    Some(output)
}

// The first and last records can share their lines with the surrounding
// braces. Preserve every physical boundary of a named table.
fn csv_options(options: &str) -> Option<()> {
    let mut saw_separator = false;
    let mut saw_trim = false;
    let parts = crate::alignment::comma_parts(options)?;
    for part in parts {
        let (key, value) = part.split_once('=')?;
        let key = key.trim().trim_start_matches("/pgfplots/table/");
        let value = value.trim();
        let value = value
            .strip_prefix('{')
            .and_then(|v| v.strip_suffix('}'))
            .unwrap_or(value);
        match key {
            "col sep" if !saw_separator && value == "comma" => saw_separator = true,
            "trim cells" if !saw_trim && value == "true" => saw_trim = true,
            _ => return None,
        }
    }
    (saw_separator && saw_trim).then_some(())
}

fn numeric_cell(cell: &str) -> bool {
    let cell = cell
        .strip_prefix('+')
        .or_else(|| cell.strip_prefix('-'))
        .unwrap_or(cell);
    let (mantissa, exponent) = cell
        .find(['e', 'E'])
        .map_or((cell, None), |at| (&cell[..at], Some(&cell[at + 1..])));
    if let Some(exponent) = exponent {
        let exponent = exponent
            .strip_prefix('+')
            .or_else(|| exponent.strip_prefix('-'))
            .unwrap_or(exponent);
        if exponent.is_empty() || !exponent.bytes().all(|byte| byte.is_ascii_digit()) {
            return false;
        }
    }
    let digits = mantissa.bytes().filter(u8::is_ascii_digit).count();
    if mantissa.matches('.').count() > 1
        || mantissa
            .bytes()
            .any(|byte| !byte.is_ascii_digit() && byte != b'.')
    {
        return false;
    }
    digits > 0
}

// A blank line separates scanlines of a mesh. Measure each independently and
// keep every original line ending, indent and numeric spelling.
fn coordinate_columns(source: &str, body: Range<usize>, plan: &mut RuleEdits) -> Option<()> {
    let mut rows: Vec<(Range<usize>, Vec<&str>)> = Vec::new();
    let mut widths = Vec::new();
    let mut offset = body.start;
    for line in source[body]
        .split_inclusive('\n')
        .chain(std::iter::once(""))
    {
        let start = offset;
        offset += line.len();
        let record = line.trim_matches([' ', '\t', '\r', '\n']);
        if record.is_empty() {
            if rows.len() >= 2 {
                for (range, fields) in &rows {
                    write_coordinate(source, range, fields, &widths, plan);
                }
            }
            rows.clear();
            widths.clear();
            continue;
        }
        let point = record.strip_prefix('(')?.strip_suffix(')')?;
        let fields: Vec<_> = point
            .split(',')
            .map(|s| s.trim_matches([' ', '\t']))
            .collect();
        if !matches!(fields.len(), 2 | 3) || !fields.iter().all(|s| numeric_cell(s)) {
            return None;
        }
        measure_fields(&mut widths, &fields)?;
        let begin = start + line.find('(')? + 1;
        rows.push((begin..begin + point.len(), fields));
    }
    Some(())
}

fn write_coordinate(
    source: &str,
    range: &Range<usize>,
    fields: &[&str],
    widths: &[usize],
    plan: &mut RuleEdits,
) {
    let mut text = String::new();
    for (i, field) in fields.iter().enumerate() {
        if i > 0 {
            text.push(',');
            text.extend(std::iter::repeat_n(
                ' ',
                widths[i - 1] - fields[i - 1].len() + 1,
            ));
        }
        text.push_str(field);
    }
    if source[range.clone()] != text {
        plan.edits.replace(range.clone(), text);
    }
}

pub fn coordinate_edits(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<RuleEdits, FormatError> {
    if !config.config.tikz_alignment() {
        return Ok(RuleEdits::default());
    }
    let parsed = parsing.snapshot(source, true, true)?;
    let analysis = parsed.analysis(&config.config);
    let mut plan = RuleEdits::default();
    // The TikZ scanner ends the first addplot block body at the opening brace
    // of a recognized coordinates list. Other plot readers own their data.
    for block in parsed.blocks.as_deref().expect("plot blocks") {
        let open = block.body.end;
        if block.kind != syntax::BlockKind::TikzPath
            || block.name != "addplot"
            || block.begin.is_empty()
            || source.as_bytes().get(open) != Some(&b'{')
            || crate::packages::circuits_timing::coordinate_list_open(
                &source[..block.end.start],
                block.begin.end,
            ) != Some(open)
            || !analysis
                .model()
                .invocation_context_at(block.begin.start)
                .has_package("pgfplots")
        {
            continue;
        }
        let Some(end) =
            crate::tikz_scan::group_end(source, open, block.end.start, &parsed.protected)
        else {
            continue;
        };
        if syntax::overlaps(&(open..end), &parsed.protected) || !source[open..end].contains('\n') {
            continue;
        }
        plan.reads.push(block.begin.start..end);
        let before = plan.edits.len();
        if coordinate_columns(source, open + 1..end - 1, &mut plan).is_none() {
            plan.edits.truncate(before);
        }
    }
    Ok(plan)
}

fn identifier_cell(cell: &str) -> bool {
    let mut bytes = cell.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn csv_cell(cell: &str, header: bool) -> Option<&str> {
    let trimmed = cell.trim_matches(' ');
    if trimmed.bytes().any(|byte| byte == b'\t' || byte == b'\r')
        || !(if header {
            identifier_cell(trimmed)
        } else {
            trimmed.is_empty() || numeric_cell(trimmed)
        })
    {
        return None;
    }
    Some(trimmed)
}

fn comma_rows(data: &str, base: &str, unit: &str, newline: &str) -> Option<String> {
    // Only the physical newlines framing the data group are removed. Record
    // validation happens before any trimming or splitting that could hide an
    // empty first, last, or interior row.
    let frame = if data.starts_with("\r\n") {
        "\r\n"
    } else if data.starts_with('\n') {
        "\n"
    } else {
        return None;
    };
    if frame != newline || !data.ends_with(frame) || data.len() < frame.len() * 2 {
        return None;
    }
    let records = &data[frame.len()..data.len() - frame.len()];
    if records.is_empty() || records.starts_with(frame) || records.ends_with(frame) {
        return None;
    }
    let rows = records.split(frame).collect::<Vec<_>>();
    if rows.len() < 2 || rows.iter().any(|row| row.trim().is_empty()) {
        return None;
    }
    let mut formatted = Vec::with_capacity(rows.len());
    let mut widths = Vec::new();
    let mut columns = None;
    for (index, row) in rows.into_iter().enumerate() {
        if row.contains(['\r', '\n']) {
            return None;
        }
        let fields = row.split(',').collect::<Vec<_>>();
        if fields.len() < 2 || columns.is_some_and(|count| count != fields.len()) {
            return None;
        }
        columns = Some(fields.len());
        if widths.is_empty() {
            widths.resize(fields.len(), 0);
        }
        let cells = fields
            .into_iter()
            .map(|field| csv_cell(field, index == 0))
            .collect::<Option<Vec<_>>>()?;
        for (width, field) in widths.iter_mut().zip(&cells) {
            *width = (*width).max(UnicodeWidthStr::width(*field));
        }
        formatted.push(cells);
    }
    if widths.len() < 2 {
        return None;
    }
    let mut output = String::with_capacity(data.len() + formatted.len() * unit.len());
    output.push_str(frame);
    for (row_index, row) in formatted.iter().enumerate() {
        if row_index > 0 {
            output.push_str(frame);
        }
        output.push_str(base);
        output.push_str(unit);
        for (column, field) in row.iter().enumerate() {
            output.push_str(field);
            if column + 1 < row.len() {
                output.push(',');
                if !field.is_empty() {
                    output.extend(std::iter::repeat_n(
                        ' ',
                        widths[column] - UnicodeWidthStr::width(*field) + 1,
                    ));
                }
            }
        }
    }
    output.push_str(frame);
    output.push_str(base);
    Some(output)
}

fn named_rows(data: &str, slash: bool, base: &str, unit: &str) -> Option<String> {
    if !data.contains('\n') || data.contains(['%', '#']) {
        return None;
    }
    let mut widths = Vec::<usize>::new();
    let mut rows = Vec::new();
    let mut previous_terminated = true;
    let mut records = 0;
    for line in data.split_inclusive('\n') {
        let body = line.trim_end_matches(['\r', '\n']);
        let value = body.trim_matches([' ', '\t']);
        if value.is_empty() {
            rows.push((line, body, Vec::new(), false));
            continue;
        }
        if !previous_terminated || value.contains('\t') {
            return None;
        }
        let stripped = slash.then(|| value.strip_suffix(r"\\")).flatten();
        let value = stripped.unwrap_or(value);
        if slash && value.contains(r"\\") {
            return None;
        }
        let fields = cells(value)?;
        if fields.len() < 2 {
            return None;
        }
        measure_fields(&mut widths, &fields)?;
        records += 1;
        previous_terminated = !slash || stripped.is_some();
        rows.push((line, body, fields, stripped.is_some()));
    }
    if records < 2 {
        return None;
    }
    let mut output = String::with_capacity(data.len());
    for (index, (line, body, fields, terminated)) in rows.into_iter().enumerate() {
        if fields.is_empty() {
            if index > 0 && !line.ends_with('\n') {
                output.push_str(base);
            }
        } else {
            if index > 0 {
                output.push_str(base);
                output.push_str(unit);
            } else {
                output.push_str(&body[..body.len() - body.trim_start_matches([' ', '\t']).len()]);
            }
            write_fields(&mut output, &fields, &widths);
            if terminated {
                output.push_str(r"\\");
            }
        }
        output.push_str(&line[body.len()..]);
    }
    if data.ends_with('\n') {
        output.push_str(base);
    }
    Some(output)
}

fn simple_group_after(source: &str, end: usize) -> Option<(Range<usize>, usize)> {
    let open = crate::trivia::skip(source, end);
    let close = syntax::balanced_end(source, open, b'{', b'}')?;
    Some((open..close, close))
}

fn builtin_arguments_at<'a>(
    analysis: &'a SourceAnalysis<'_>,
    at: usize,
    name: &str,
) -> Option<(&'a str, RuleOrigin, &'a RuleMeaning)> {
    let model = analysis.model();
    model
        .invocation_rule(at)
        .map(|rule| (rule.name.as_str(), rule.origin, &rule.meaning))
        .or_else(|| {
            if model
                .rules()
                .iter()
                .any(|rule| rule.name == name && rule.origin != RuleOrigin::Builtin)
            {
                return None;
            }
            model
                .resolved_rule(name)
                .map(|rule| (rule.name.as_str(), rule.origin, &rule.meaning))
        })
}

fn direct_table_package_load(
    source: &str,
    at: usize,
    command_end: usize,
    analysis: &SourceAnalysis<'_>,
    config: &CompiledConfig,
) -> Option<usize> {
    let model = analysis.model();
    let known_builtin = match builtin_arguments_at(analysis, at, "usepackage") {
        Some((name, origin, meaning)) => {
            name == "usepackage"
                && origin == RuleOrigin::Builtin
                && matches!(meaning, RuleMeaning::Arguments(_))
        }
        // usepackage participates in package context but has no ordinary
        // invocation-rule entry in this command registry.
        None => {
            !config.config.syntax.commands.contains_key("usepackage")
                && !config.config.arguments.rules.contains_key("usepackage")
                && !model
                    .rules()
                    .iter()
                    .any(|rule| rule.name == "usepackage" && rule.origin != RuleOrigin::Builtin)
                && !model
                    .declarations()
                    .iter()
                    .any(|declaration| declaration.span.contains(&at))
                && !model
                    .environment_declarations()
                    .iter()
                    .any(|declaration| declaration.span.contains(&at))
                && !model
                    .opaque_ranges()
                    .iter()
                    .any(|range| range.contains(&at))
        }
    };
    if !known_builtin
        || model
            .invocation_context_at(at)
            .possibly_has_package("pgfplotstable")
        || model
            .conditionals()
            .iter()
            .any(|condition| condition.span.contains(&at))
        || model
            .declarations()
            .iter()
            .any(|declaration| declaration.span.contains(&at))
        || model
            .environment_declarations()
            .iter()
            .any(|declaration| declaration.span.contains(&at))
    {
        return None;
    }
    let cursor = crate::trivia::skip(source, command_end);
    if source.as_bytes().get(cursor) == Some(&b'[') {
        return None;
    }
    let (package, package_end) = simple_group_after(source, command_end)?;
    (source[package.start + 1..package.end - 1].trim() == "pgfplotstable").then_some(package_end)
}

fn strict_csv_prefix(
    table_at: usize,
    local_load: (usize, usize),
    analysis: &SourceAnalysis<'_>,
    config: &CompiledConfig,
) -> bool {
    let model = analysis.model();
    let table_context = model.invocation_context_at(table_at);
    if !config.config.syntax.package_load_events.is_empty()
        || !config.config.syntax.command_import_events.is_empty()
        || !config.config.syntax.environment_alias_events.is_empty()
        || !config.config.syntax.environment_argument_events.is_empty()
        || !config.config.syntax.verbatim_environment_events.is_empty()
        || model
            .opaque_ranges()
            .iter()
            .any(|range| range.start < table_at)
        || model
            .conditionals()
            .iter()
            .any(|condition| condition.span.contains(&table_at))
        || !builtin_arguments_at(analysis, table_at, "pgfplotstableread").is_some_and(
            |(name, origin, meaning)| {
                name == "pgfplotstableread"
                    && origin == RuleOrigin::Builtin
                    && matches!(meaning, RuleMeaning::Arguments(_))
            },
        )
        || !table_context.has_package("pgfplotstable")
    {
        return false;
    }

    // Require this direct, option-free built-in package load to establish
    // package state, but permit safe content around it and TeX fragments.
    let builtin_load = match builtin_arguments_at(analysis, local_load.0, "usepackage") {
        Some((name, origin, meaning)) => {
            name == "usepackage"
                && origin == RuleOrigin::Builtin
                && matches!(meaning, RuleMeaning::Arguments(_))
        }
        None => {
            !config.config.syntax.commands.contains_key("usepackage")
                && !config.config.arguments.rules.contains_key("usepackage")
                && !model
                    .rules()
                    .iter()
                    .any(|rule| rule.name == "usepackage" && rule.origin != RuleOrigin::Builtin)
                && !model
                    .declarations()
                    .iter()
                    .any(|declaration| declaration.span.contains(&local_load.0))
                && !model
                    .environment_declarations()
                    .iter()
                    .any(|declaration| declaration.span.contains(&local_load.0))
                && !model
                    .opaque_ranges()
                    .iter()
                    .any(|range| range.contains(&local_load.0))
        }
    };
    builtin_load
        && !model
            .invocation_context_at(local_load.0)
            .possibly_has_package("pgfplotstable")
        && !model
            .conditionals()
            .iter()
            .any(|condition| condition.span.contains(&local_load.0))
        && local_load.1 <= table_at
        && table_context.package_position("pgfplotstable") == Some(local_load.1)
}

fn changes_table_reader(name: &str, options: &str) -> bool {
    if name != "pgfplotstableset" {
        return options.contains("table/") || options.contains("/pgfplots/table");
    }
    crate::alignment::comma_parts(options).is_none_or(|parts| {
        parts.iter().any(|part| {
            let key = part.split_once('=').map_or(*part, |(key, _)| key).trim();
            !matches!(
                key,
                "" | "columns" | "precision" | "fixed" | "sci" | "fixed zerofill"
            ) && !key.starts_with("columns/")
                && !key.starts_with("every head row/")
                && !key.starts_with("every last row/")
        })
    })
}

fn table_read_range(source: &str, at: usize, data_end: usize, named: bool) -> Range<usize> {
    let line_start = source[..at].rfind('\n').map_or(0, |at| at + 1);
    let read_end = if named {
        source[data_end..]
            .find('\n')
            .map_or(source.len(), |at| data_end + at)
    } else {
        data_end
    };
    line_start..read_end
}

fn table_row_separator(
    options: &str,
    named: bool,
    inherited_reader: bool,
    csv: bool,
) -> Option<bool> {
    if csv {
        Some(false)
    } else if !named || !inherited_reader {
        slash_rows(options)
    } else {
        None
    }
}

pub fn table_edits(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<RuleEdits, FormatError> {
    let tables = config.config.plot_tables();
    if tables == crate::config::PlotTables::Preserve {
        return Ok(RuleEdits::default());
    }
    let parsed = parsing.snapshot(source, true, false)?;
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let unit = config.config.indent.unit("tikz-path", "addplot");
    let mut plan = RuleEdits::default();
    let mut inherited_reader = false;
    let mut csv_inherited_settings = false;
    let mut local_table_load = None;
    let analysis = parsed.analysis(&config.config);
    for token in parsed.tokens.as_deref().expect("plot tokens") {
        if token.kind != syntax::TokenKind::Command {
            continue;
        }
        let Some((name, command_end)) = syntax::command_at(source, token.span.start) else {
            continue;
        };
        let name = name.trim_end_matches('*');
        if name == "usepackage"
            && let Some(end) =
                direct_table_package_load(source, token.span.start, command_end, &analysis, config)
        {
            local_table_load = Some((token.span.start, end));
        }
        if matches!(name, "pgfplotstableset" | "pgfplotsset" | "pgfkeys") {
            let arg = crate::trivia::skip(source, command_end);
            if let Some(end) = syntax::balanced_end(source, arg, b'{', b'}') {
                plan.reads.push(token.span.start..end);
                let options = &source[arg + 1..end - 1];
                let changed_reader = changes_table_reader(name, options);
                inherited_reader |= changed_reader;
                csv_inherited_settings |= name == "pgfplotstableset" || changed_reader;
            }
            continue;
        }
        let named = name == "pgfplotstableread";
        let args = match name {
            "addplot" if tables.inline() => {
                crate::packages::circuits_timing::plot_table(source, command_end)
            }
            "pgfplotstableread" if tables.named() => {
                crate::packages::circuits_timing::table_arguments(source, command_end)
            }
            _ => continue,
        };
        let Some((options, data)) = args else {
            continue;
        };
        let read_range = table_read_range(source, token.span.start, data.end, named);
        let line_start = read_range.start;
        plan.reads.push(read_range);
        // Token::Protected spans the complete package reader, while the
        // table-specific options/data ranges are derived from its same opener.
        if !parsed.tokens.as_deref().is_some_and(|tokens| {
            tokens.iter().any(|token| {
                token.kind == syntax::TokenKind::Protected
                    && token.span.start <= options.start
                    && token.span.end >= data.end
            })
        }) {
            continue;
        }
        let options = &source[options];
        let options_inner = options
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or("");
        let csv = named
            && csv_options(options_inner).is_some()
            && local_table_load
                .is_some_and(|load| strict_csv_prefix(token.span.start, load, &analysis, config))
            && !csv_inherited_settings;
        let Some(slash) = table_row_separator(options_inner, named, inherited_reader, csv) else {
            continue;
        };
        let line = &source[line_start..token.span.start];
        let base = &line[..line.len() - line.trim_start_matches([' ', '\t']).len()];
        let body = data.start + 1..data.end - 1;
        if named && (line != base || !standalone_target(&source[data.end..])) {
            continue;
        }
        let original = &source[body.clone()];
        let rendered = if csv {
            comma_rows(original, base, &unit, newline)
        } else if named {
            named_rows(original, slash, base, &unit)
        } else {
            render(original, slash, base, &unit, newline)
        };
        if let Some(text) = rendered
            && text != original
        {
            plan.edits.replace(body, text);
        }
    }
    Ok(plan)
}

fn standalone_target(rest: &str) -> bool {
    let target = rest.trim_start_matches([' ', '\t', '\r', '\n']);
    let Some((_, end)) = syntax::command_at(target, 0) else {
        return false;
    };
    let tail = target[end..].split('\n').next().unwrap_or("").trim();
    tail.is_empty() || tail.starts_with('%')
}
