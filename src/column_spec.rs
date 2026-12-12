//! Bounded literal column-preamble parsing for source alignment.

use super::Justification;
use crate::edit_plan::RuleEdits;
use crate::parse_context::ParseContext;
use crate::syntax::{LayoutToken as Token, TokenKind};
use crate::{CompiledConfig, FormatError, packages, syntax};
use std::collections::{HashMap, HashSet};
use std::ops::Range;

#[path = "column_spec/declarations.rs"]
mod declarations;
#[path = "column_spec/tabularray.rs"]
mod tabularray;

const MAX_COLUMNS: usize = 4096;
const MAX_DEPTH: usize = 32;

pub fn preamble_edits(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<RuleEdits, FormatError> {
    use super::ColumnSpecLayout;
    use unicode_width::UnicodeWidthStr;
    let mut plan = declarations::collect(source, config, parsing)?;
    if !source.contains("\\begin") {
        return Ok(plan);
    }
    let parsed = parsing.snapshot(source, true, false)?;
    let tokens = parsed
        .tokens
        .as_deref()
        .expect("column specification tokens");
    let analysis = parsed.analysis(&config.config);
    let environments = parsed.environment_ranges(&config.config)?;
    let mut declared = None;
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    for env in environments {
        let rule = config.config.alignment.rules.get(&env.name);
        let mode = rule
            .and_then(|rule| rule.column_spec)
            .unwrap_or(config.config.alignment.column_spec);
        if mode == ColumnSpecLayout::Preserve
            || (env.name != "spreadtab" && packages::column_spec_slot(&env.name).is_none())
            || config
                .config
                .syntax
                .environment_arguments
                .contains_key(&env.name)
            || syntax::is_protected(env.begin.start, &parsed.protected)
            || analysis.declared_environments().contains(&env.name)
        {
            continue;
        }
        let header_end = crate::layout::environment_header_end(
            source,
            env.body.clone(),
            &env.name,
            &config.config,
            &analysis,
        );
        let header = &source[env.body.start..header_end];
        let line = source[..env.begin.start].rfind('\n').map_or(0, |at| at + 1);
        plan.reads.push(line..header_end);
        let Some(selected) = preamble_columns(env, header, &analysis) else {
            continue;
        };
        let outer = selected.start + env.body.start - 1..selected.end + env.body.start + 1;
        let dialect = if packages::tables::is_tabularray(&env.name) {
            PreambleDialect::Tabularray
        } else {
            PreambleDialect::Array
        };
        let Some(preamble) = preamble_range(header, selected, dialect) else {
            continue;
        };
        let body = preamble.body.start + env.body.start..preamble.body.end + env.body.start;
        let protected = parsed
            .protected
            .partition_point(|range| range.end <= body.start);
        if parsed.protected[protected..]
            .iter()
            .take_while(|range| range.start < body.end)
            .any(|range| *range != outer)
            || has_format_directive(&source[outer])
        {
            continue;
        }
        let line = source[..body.start].rfind('\n').map_or(0, |at| at + 1);
        if mode == ColumnSpecLayout::Auto
            && !source[line..body.end]
                .lines()
                .any(|line| UnicodeWidthStr::width(line) > config.config.wrap.columns)
        {
            continue;
        }
        let text = &source[body.clone()];
        let declared = declared.get_or_insert_with(|| declared_types(source, tokens, config));
        let Some(columns) = layout_columns(text, declared.at(env.begin.start), dialect) else {
            continue;
        };
        if columns.len() < 2 {
            continue;
        }
        let indent: String = source[line..body.start]
            .chars()
            .take_while(|c| matches!(c, ' ' | '\t'))
            .collect();
        let unit = config.config.indent.unit("environment", &env.name);
        let replacement =
            render_preamble(text, &columns, preamble.boundary, newline, &indent, &unit);
        plan.edits.replace(body, replacement);
    }
    if let Some(declared) = declared {
        plan.reads.extend(declared.reads);
    }
    Ok(plan)
}

fn preamble_columns(
    env: &syntax::Environment,
    header: &str,
    analysis: &crate::source_analysis::SourceAnalysis<'_>,
) -> Option<Range<usize>> {
    if env.name != "spreadtab"
        || !analysis
            .model()
            .invocation_context_at(env.begin.start)
            .has_package("spreadtab")
    {
        return header_columns(&env.name, header)?.columns;
    }
    let table = header.rfind("{tabular}")?;
    if header[..table].trim() != "{" {
        return None;
    }
    let start = table + "{tabular}".len();
    let end = syntax::balanced_end(header, start, b'{', b'}')?;
    (header[end..].trim() == "}").then_some(start + 1..end - 1)
}

fn render_preamble(
    text: &str,
    columns: &[Range<usize>],
    boundary: PreambleBoundary,
    newline: &str,
    indent: &str,
    unit: &str,
) -> String {
    let mut replacement = String::new();
    let mut previous = 0;
    for (index, range) in columns.iter().enumerate() {
        let gap = &text[previous..range.start];
        if boundary == PreambleBoundary::Braces || index > 0 {
            preamble_boundary(&mut replacement, gap, newline, indent, unit);
        } else {
            replacement.push_str(gap);
        }
        replacement.push_str(&text[range.clone()]);
        previous = range.end;
    }
    if boundary == PreambleBoundary::Braces {
        preamble_boundary(&mut replacement, &text[previous..], newline, indent, "");
    } else {
        replacement.push_str(&text[previous..]);
    }
    replacement
}

fn has_format_directive(source: &str) -> bool {
    // This pass alone may edit a table's built-in protected header. Disallow
    // directives even when their ranges are subsumed by that exact header.
    source.lines().any(|line| {
        line.split_once('%').is_some_and(|(_, comment)| {
            let Some((namespace, action)) = comment.trim().split_once(':') else {
                return false;
            };
            matches!(namespace, "tift" | "tex-fmt")
                && matches!(action.trim(), "off" | "on" | "skip")
        })
    })
}

fn preamble_boundary(output: &mut String, gap: &str, newline: &str, indent: &str, unit: &str) {
    if let Some(end) = gap.rfind('\n') {
        // Keep existing comments and paragraph boundaries. Only the indent of
        // the following column belongs to this layout stage.
        output.push_str(&gap[..=end]);
    } else {
        // Avoid inserting a TeX space token at a tight boundary.
        if gap.is_empty() {
            output.push('%');
        }
        output.push_str(newline);
    }
    output.push_str(indent);
    output.push_str(unit);
}

struct ParsedHeader {
    columns: Option<Range<usize>>,
}

/// A recognized header can omit its optional column argument.
fn header_columns(name: &str, header: &str) -> Option<ParsedHeader> {
    if matches!(name, "tabu" | "longtabu") {
        let group = packages::tables::tabu_column_spec(header, 0..header.len())?;
        return Some(ParsedHeader {
            columns: Some(group.start + 1..group.end - 1),
        });
    }
    let signature = packages::header_signature(name)?;
    let slot = packages::column_spec_slot(name)?;
    let mut at = 0;
    let mut selected = None;
    for (index, kind) in signature.bytes().enumerate() {
        let before = at;
        at = skip(header, at);
        let body = match kind {
            b'o' | b'O'
                if header.as_bytes().get(at) == Some(&b'[') && (kind == b'o' || before == at) =>
            {
                group(header, at, b'[', b']')?
            }
            b'o' | b'O' => continue,
            b'm' => group(header, at, b'{', b'}')?,
            _ => return None,
        };
        at = body.end + 1;
        if index == slot {
            selected = Some(body);
        }
    }
    Some(ParsedHeader { columns: selected })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PreambleDialect {
    Array,
    Tabularray,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PreambleBoundary {
    Braces,
    BareValue,
}

struct PreambleRange {
    body: Range<usize>,
    boundary: PreambleBoundary,
}

fn preamble_range(
    header: &str,
    selected: Range<usize>,
    dialect: PreambleDialect,
) -> Option<PreambleRange> {
    if dialect == PreambleDialect::Array {
        return Some(PreambleRange {
            body: selected,
            boundary: PreambleBoundary::Braces,
        });
    }
    // tabularray accepts a bare preamble, or inner options containing a
    // colspec value. The literal preamble parser distinguishes bare data from
    // arbitrary key lists. For a repeated key only the effective value matters.
    let mut result = None;
    let mut start = selected.start;
    for part in parts(&header[selected.clone()])? {
        let end = start + part.len();
        let key = skip(header, start);
        if key < end && header[key..end].starts_with("colspec") {
            let equal = skip(header, key + "colspec".len());
            if equal < end && header.as_bytes()[equal] == b'=' {
                let value = skip(header, equal + 1);
                let significant_end = start + part.trim_end().len();
                if value >= significant_end {
                    return None;
                }
                result = if header.as_bytes()[value] == b'{' {
                    let body = group(header, value, b'{', b'}')?;
                    if body.end >= end
                        || crate::trivia::skip_until(header, body.end + 1, end) != end
                    {
                        return None;
                    }
                    Some(PreambleRange {
                        body,
                        boundary: PreambleBoundary::Braces,
                    })
                } else {
                    Some(PreambleRange {
                        body: value..significant_end,
                        boundary: PreambleBoundary::BareValue,
                    })
                };
            }
        }
        start = end + 1;
    }
    result.or(Some(PreambleRange {
        body: selected,
        boundary: PreambleBoundary::Braces,
    }))
}

#[derive(Default)]
struct PreambleLayout {
    columns: Vec<Range<usize>>,
    pending: Option<Range<usize>>,
}

impl PreambleLayout {
    /// A prefix or intervening rule belongs to the next column. A trailing
    /// modifier belongs to the preceding one. Each repeat is one source unit.
    fn record(&mut self, kind: u8, span: Range<usize>) -> Option<()> {
        match kind {
            b'|' | b':' | b'>' | b'@' | b'!' => {
                let end = span.end;
                self.pending.get_or_insert(span).end = end;
            }
            b'<' => {
                if self.pending.is_some() {
                    return None;
                }
                self.columns.last_mut()?.end = span.end;
            }
            _ => {
                let start = self
                    .pending
                    .take()
                    .map_or(span.start, |pending| pending.start);
                self.columns.push(start..span.end);
            }
        }
        Some(())
    }
}

fn layout_columns(
    source: &str,
    declared: &DeclaredTypes,
    dialect: PreambleDialect,
) -> Option<Vec<Range<usize>>> {
    let mut layout = PreambleLayout::default();
    if dialect == PreambleDialect::Tabularray {
        tabularray::record_preamble(source, declared, &mut layout).ok()?;
    } else {
        parse_into(source, &mut Vec::new(), 0, declared, Some(&mut layout))?;
    }
    if let Some(pending) = layout.pending {
        layout.columns.last_mut()?.end = pending.end;
    }
    Some(layout.columns)
}

pub(super) const TABULARRAY_STYLE_COMMANDS: &[&str] = &[
    "SetCell",
    "SetCells",
    "SetRow",
    "SetRows",
    "SetColumn",
    "SetColumns",
];

#[derive(Default, Clone)]
pub(super) struct DeclaredTypes {
    columns: HashSet<u8>,
    literal_columns: HashMap<u8, LiteralColumn>,
    rows: HashSet<u8>,
    literal_rows: HashMap<u8, LiteralColumn>,
    selectors: HashSet<String>,
    tabularray_defaults: bool,
}

#[derive(Clone, Copy)]
struct LiteralColumn {
    arguments: usize,
    style: CellStyle,
}

impl DeclaredTypes {
    pub(super) fn overrides_column(&self, column: u8) -> bool {
        self.columns.contains(&column)
    }

    fn for_rows(&self) -> Self {
        let mut result = self.clone();
        result.columns.clone_from(&self.rows);
        result.literal_columns.clone_from(&self.literal_rows);
        result
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct CellStyle {
    pub justification: Option<Justification>,
    pub decimal: Option<&'static [char]>,
    pub colspan: Option<usize>,
    pub rowspan: Option<usize>,
}

impl CellStyle {
    fn overlay(&mut self, newer: Self) {
        if newer.justification.is_some() {
            self.decimal = newer.decimal;
        }
        self.justification = newer.justification.or(self.justification);
        self.colspan = newer.colspan.or(self.colspan);
        self.rowspan = newer.rowspan.or(self.rowspan);
    }
}

pub(super) enum TableSpec {
    Columns(Vec<CellStyle>),
    Uniform(Justification),
    EquationPairs,
    Tabularray(Box<tabularray::Spec>),
}

impl TableSpec {
    pub const fn is_tabularray(&self) -> bool {
        matches!(self, Self::Tabularray(_))
    }

    pub fn column_count(&self) -> usize {
        match self {
            Self::Columns(columns) => columns.len(),
            Self::Uniform(_) => 0,
            Self::EquationPairs => 2,
            Self::Tabularray(spec) => spec.column_count(),
        }
    }

    pub fn style(&self, row: usize, column: usize, rows: usize, columns: usize) -> CellStyle {
        match self {
            Self::Columns(styles) => styles.get(column - 1).copied().unwrap_or_default(),
            Self::Uniform(alignment) => CellStyle {
                justification: Some(*alignment),
                ..CellStyle::default()
            },
            Self::EquationPairs => CellStyle {
                justification: Some(if column.is_multiple_of(2) {
                    Justification::Left
                } else {
                    Justification::Right
                }),
                ..CellStyle::default()
            },
            Self::Tabularray(spec) => spec.style(row, column, rows, columns),
        }
    }

    pub fn body_styles(
        source: &str,
        opaque: &[Range<usize>],
        cells: impl Iterator<Item = (usize, usize, Range<usize>)>,
    ) -> Result<tabularray::BodyStyles, ()> {
        tabularray::BodyStyles::parse(source, opaque, cells)
    }
}

pub fn column_declaration(source: &str, end: usize) -> Option<(&str, Range<usize>)> {
    let key = group(source, skip(source, end), b'{', b'}')?;
    let letter = source[key.clone()].trim();
    if letter.len() != 1 || !letter.is_ascii() {
        return None;
    }
    let start = skip(source, key.end + 1);
    let mut cursor = start;
    for _ in 0..2 {
        if source.as_bytes().get(cursor) == Some(&b'[') {
            cursor = skip(source, group(source, cursor, b'[', b']')?.end + 1);
        }
    }
    let body = group(source, cursor, b'{', b'}')?;
    Some((letter, start..body.end + 1))
}

#[derive(Default)]
pub(super) struct TypeHistory {
    initial: DeclaredTypes,
    changes: Vec<(usize, DeclaredTypes)>,
    pub(super) reads: Vec<Range<usize>>,
}

impl TypeHistory {
    pub(super) fn at(&self, offset: usize) -> &DeclaredTypes {
        self.changes[..self.changes.partition_point(|(at, _)| *at <= offset)]
            .last()
            .map_or(&self.initial, |(_, types)| types)
    }
}

pub(super) fn declared_types(
    source: &str,
    tokens: &[Token],
    config: &CompiledConfig,
) -> TypeHistory {
    use crate::source_model::SourceModel;
    let events = &config.config.syntax.column_import_events;
    let loaders = events
        .iter()
        .any(|event| event.loader.is_some())
        .then(|| SourceModel::loader_positions(source, None));
    let mut imports = events
        .iter()
        .filter_map(|event| {
            Some((
                SourceModel::import_offset(
                    source,
                    event.at,
                    event.loader.as_ref(),
                    loaders.as_ref(),
                )?,
                &event.columns,
            ))
        })
        .peekable();
    let mut history = TypeHistory::default();
    let mut declared = DeclaredTypes::default();
    for token in tokens {
        while let Some((at, columns)) = imports.next_if(|(at, _)| *at <= token.span.start) {
            for (letter, body) in columns {
                let [byte] = letter.as_bytes() else { continue };
                declared.columns.insert(*byte);
                declared.literal_columns.remove(byte);
                if let Some(column) = body.as_ref().and_then(|body| literal_column(body, 0)) {
                    declared.literal_columns.insert(*byte, column);
                }
            }
            history.changes.push((at, declared.clone()));
        }
        if token.kind != TokenKind::Command {
            continue;
        }
        let Some((name, end)) = syntax::command_at(source, token.span.start) else {
            continue;
        };
        if matches!(name, "SetTblrInner" | "SetTblrDefault") {
            declared.tabularray_defaults = true;
            if !events.is_empty() {
                history.changes.push((end, declared.clone()));
            }
        }
        let selector = matches!(name, "NewTblrChildSelector" | "NewTblrChildIndexer");
        let column = matches!(
            name,
            "newcolumntype"
                | "renewcolumntype"
                | "NewColumnType"
                | "NewTblrColumnType"
                | "NewTblrColumnRowType"
                | "NewColumnRowType"
        );
        let row = matches!(
            name,
            "NewRowType" | "NewTblrRowType" | "NewTblrColumnRowType" | "NewColumnRowType"
        );
        if (selector || column || row)
            && let Some(body) = group(source, skip(source, end), b'{', b'}')
        {
            let read_end =
                column_declaration(source, end).map_or(body.end + 1, |(_, span)| span.end);
            history.reads.push(token.span.start..read_end);
            let letter = source[body.clone()].trim();
            if selector {
                declared.selectors.insert(letter.to_owned());
            } else if let [byte] = letter.as_bytes() {
                // Complete local declarations take precedence over common
                // column defaults; opaque declarations keep the fallback.
                let literal = literal_column(source, body.end + 1);
                if column {
                    declared.columns.insert(*byte);
                    declared.literal_columns.remove(byte);
                    if let Some(column) = literal {
                        declared.literal_columns.insert(*byte, column);
                    }
                }
                if row {
                    declared.rows.insert(*byte);
                    declared.literal_rows.remove(byte);
                    if let Some(row) = literal {
                        declared.literal_rows.insert(*byte, row);
                    }
                }
            }
            if !events.is_empty() {
                history.changes.push((end, declared.clone()));
            }
        }
    }
    if events.is_empty() {
        history.initial = declared;
    }
    history
}

pub(super) fn for_environment(
    name: &str,
    header: &str,
    declared: &DeclaredTypes,
) -> Option<TableSpec> {
    let environment = if name == "empheq" {
        empheq_environment(header)?
    } else {
        name
    };
    match environment {
        "matrix*" | "pmatrix*" | "bmatrix*" | "Bmatrix*" | "vmatrix*" | "Vmatrix*"
        | "smallmatrix*" | "psmallmatrix*" | "bsmallmatrix*" | "Bsmallmatrix*"
        | "vsmallmatrix*" | "Vsmallmatrix*" => {
            return Some(TableSpec::Uniform(match header.trim() {
                "[l]" => Justification::Left,
                "[c]" => Justification::Center,
                "[r]" => Justification::Right,
                _ => return None,
            }));
        }
        "align" | "align*" | "aligned" | "alignat" | "alignat*" | "alignedat" | "flalign"
        | "flalign*" | "xalignat" | "xalignat*" | "xxalignat" => {
            return Some(TableSpec::EquationPairs);
        }
        "split" => return equation_columns("rl"),
        "eqnarray" | "eqnarray*" => return equation_columns("rcl"),
        name if matches!(name, "IEEEeqnarray" | "IEEEeqnarray*")
            || packages::equation_floats::ieee_box(name) =>
        {
            return equation_columns(equation_header_argument(header)?);
        }
        _ => {}
    }
    let selected = header_columns(name, header)?
        .columns
        .map(|body| &header[body]);
    if packages::tables::is_tabularray(name) {
        if declared.tabularray_defaults {
            return None;
        }
        let default = if matches!(
            name,
            "+matrix" | "+bmatrix" | "+Bmatrix" | "+pmatrix" | "+vmatrix" | "+Vmatrix"
        ) {
            Justification::Center
        } else {
            Justification::Left
        };
        let ray = tabularray::Spec::parse(selected.unwrap_or(""), default, declared).ok()?;
        Some(TableSpec::Tabularray(Box::new(ray)))
    } else {
        Some(TableSpec::Columns(parse(selected?, declared)?))
    }
}

pub(super) fn empheq_environment(header: &str) -> Option<&str> {
    let selector = equation_header_argument(header)?;
    Some(
        selector
            .split_once('=')
            .map_or(selector, |(name, _)| name)
            .trim(),
    )
}

pub(super) fn equation_header_argument(header: &str) -> Option<&str> {
    let mut at = skip(header, 0);
    while header.as_bytes().get(at) == Some(&b'[') {
        at = skip(header, group(header, at, b'[', b']')?.end + 1);
    }
    Some(header[group(header, at, b'{', b'}')?].trim())
}

fn equation_columns(spec: &str) -> Option<TableSpec> {
    if spec.is_empty() || spec.len() > MAX_COLUMNS {
        return None;
    }
    let columns = spec
        .bytes()
        .map(|byte| {
            let direction = match byte {
                b'r' | b'R' => Justification::Right,
                b'c' | b'C' => Justification::Center,
                b'l' | b'L' => Justification::Left,
                _ => return None,
            };
            Some(CellStyle {
                justification: Some(direction),
                ..Default::default()
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some(TableSpec::Columns(columns))
}

pub(super) fn multicolumn(
    text: &str,
    declared: &DeclaredTypes,
    _environment: Option<&str>,
) -> Option<(usize, Justification)> {
    let (command, mut cursor) = syntax::command_at(text, 0)?;
    if command != "multicolumn" {
        return None;
    }
    cursor = skip(text, cursor);
    let span = group(text, cursor, b'{', b'}')?;
    let count = text[span.clone()].trim().parse::<usize>().ok()?;
    if !(1..=256).contains(&count) {
        return None;
    }
    cursor = skip(text, span.end + 1);
    let spec = group(text, cursor, b'{', b'}')?;
    let parsed = parse(&text[spec], declared)?;
    (parsed.len() == 1).then_some((count, parsed[0].justification?))
}

fn parse(source: &str, declared: &DeclaredTypes) -> Option<Vec<CellStyle>> {
    let mut columns = Vec::new();
    parse_into(source, &mut columns, 0, declared, None)?;
    (!columns.is_empty()).then_some(columns)
}

fn parse_column_style(source: &str, mut cursor: usize, byte: u8) -> Option<(usize, CellStyle)> {
    let mut decimal = None;
    let align = match byte {
        b'l' => Justification::Left,
        b'c' => Justification::Center,
        b'r' => Justification::Right,
        b'p' | b'm' | b'b' => {
            cursor = skip(source, cursor);
            let mut align = Justification::Left;
            if source.as_bytes().get(cursor) == Some(&b'[') {
                let options = group(source, cursor, b'[', b']')?;
                align = option_alignment(&source[options.clone()])
                    .ok()?
                    .unwrap_or(align);
                cursor = skip(source, options.end + 1);
            }
            cursor = group(source, cursor, b'{', b'}')?.end + 1;
            align
        }
        b'X' | b'Q' | b'L' | b'C' | b'R' => {
            let align = match byte {
                b'C' => Justification::Center,
                b'R' => Justification::Right,
                _ => Justification::Left,
            };
            let after = skip(source, cursor);
            let align = if source.as_bytes().get(after) == Some(&b'[') {
                let options = group(source, after, b'[', b']')?;
                cursor = options.end + 1;
                option_alignment(&source[options]).ok()?.unwrap_or(align)
            } else {
                align
            };
            if matches!(byte, b'L' | b'C' | b'R') {
                let after = skip(source, cursor);
                if source.as_bytes().get(after) == Some(&b'{') {
                    cursor = group(source, after, b'{', b'}')?.end + 1;
                }
            }
            align
        }
        b'S' | b's' => {
            decimal = (byte == b'S').then_some(&['.', ','][..]);
            let after = skip(source, cursor);
            if source.as_bytes().get(after) == Some(&b'[') {
                cursor = group(source, after, b'[', b']')?.end + 1;
            }
            Justification::Center
        }
        // dcolumn.sty defines D{input separator}{output separator}{places}.
        b'D' => {
            for argument in 0..3 {
                cursor = skip(source, cursor);
                let body = group(source, cursor, b'{', b'}')?;
                if argument == 0 {
                    decimal = match &source[body.clone()] {
                        "." => Some(&['.'][..]),
                        "," => Some(&[','][..]),
                        _ => None,
                    };
                }
                cursor = body.end + 1;
            }
            Justification::Right
        }
        // array.sty 2.6 defines w/W{alignment}{width} fixed-width columns.
        b'w' | b'W' => {
            cursor = skip(source, cursor);
            let alignment_group = group(source, cursor, b'{', b'}')?;
            let alignment_name = source[alignment_group.clone()].trim();
            let justification = match alignment_name {
                "l" => Justification::Left,
                "c" => Justification::Center,
                "r" => Justification::Right,
                _ => return None,
            };
            cursor = skip(source, alignment_group.end + 1);
            cursor = group(source, cursor, b'{', b'}')?.end + 1;
            justification
        }
        _ => return None,
    };
    Some((
        cursor,
        CellStyle {
            justification: Some(align),
            decimal,
            ..CellStyle::default()
        },
    ))
}
fn parse_into(
    source: &str,
    output: &mut Vec<CellStyle>,
    depth: usize,
    declared: &DeclaredTypes,
    mut layout: Option<&mut PreambleLayout>,
) -> Option<()> {
    if depth >= MAX_DEPTH {
        return None;
    }
    let mut cursor = 0;
    while cursor < source.len() {
        cursor = skip(source, cursor);
        let Some(&byte) = source.as_bytes().get(cursor) else {
            break;
        };
        let start = cursor;
        cursor += 1;
        if let Some(column) = declared.literal_columns.get(&byte) {
            for _ in 0..column.arguments {
                cursor = skip(source, cursor);
                cursor = group(source, cursor, b'{', b'}')?.end + 1;
            }
            if let Some(layout) = &mut layout {
                layout.record(byte, start..cursor)?;
            }
            output.push(column.style);
            if output.len() > MAX_COLUMNS {
                return None;
            }
            continue;
        }
        if declared.columns.contains(&byte) {
            return None;
        }
        let style = match byte {
            b'|' | b':' => {
                if let Some(layout) = &mut layout {
                    layout.record(byte, start..cursor)?;
                }
                continue;
            }

            b'>' | b'<' | b'@' | b'!' => {
                cursor = skip(source, cursor);
                cursor = group(source, cursor, b'{', b'}')?.end + 1;
                if let Some(layout) = &mut layout {
                    layout.record(byte, start..cursor)?;
                }
                continue;
            }
            b'*' => {
                cursor = skip(source, cursor);
                let count = group(source, cursor, b'{', b'}')?;
                let count_value = source[count.clone()].trim().parse::<usize>().ok()?;
                cursor = skip(source, count.end + 1);
                let body = group(source, cursor, b'{', b'}')?;
                let mut repeated = Vec::new();
                parse_into(
                    &source[body.clone()],
                    &mut repeated,
                    depth + 1,
                    declared,
                    None,
                )?;
                let additional = repeated.len().checked_mul(count_value)?;
                if output.len().checked_add(additional)? > MAX_COLUMNS {
                    return None;
                }
                if !repeated.is_empty() {
                    for _ in 0..count_value {
                        output.extend_from_slice(&repeated);
                    }
                }
                cursor = body.end + 1;
                if let Some(layout) = &mut layout {
                    layout.record(byte, start..cursor)?;
                }
                continue;
            }
            // Custom column letters can consume arbitrary arguments. Their
            // arity cannot be inferred from the letter alone.
            _ => {
                let (end, style) = parse_column_style(source, cursor, byte)?;
                cursor = end;
                style
            }
        };
        // The declared column type remains authoritative; modifier bodies
        // above are retained without evaluating arbitrary TeX commands.
        if let Some(layout) = &mut layout {
            layout.record(byte, start..cursor)?;
        }
        output.push(style);
        if output.len() > MAX_COLUMNS {
            return None;
        }
    }
    Some(())
}

/// Recognize a single literal column alias and its mandatory argument count.
/// Width expressions remain opaque; declaration bodies are never executed.
fn literal_column(source: &str, start: usize) -> Option<LiteralColumn> {
    let mut cursor = skip(source, start);
    let mut arguments = 0;
    if source.as_bytes().get(cursor) == Some(&b'[') {
        let count = group(source, cursor, b'[', b']')?;
        arguments = source[count.clone()].trim().parse::<usize>().ok()?;
        if arguments > 9 {
            return None;
        }
        cursor = skip(source, count.end + 1);
        // Optional custom arguments require a distinct package-specific model.
        if source.as_bytes().get(cursor) == Some(&b'[') {
            return None;
        }
    }
    let body = group(source, cursor, b'{', b'}')?;
    let body = &source[body];
    let mut cursor = skip(body, 0);
    let mut modifier = None;
    let mut math_shift = false;
    while body.as_bytes().get(cursor) == Some(&b'>') {
        cursor = skip(body, cursor + 1);
        let content = group(body, cursor, b'{', b'}')?;
        let mut at = skip(body, content.start);
        while at < content.end {
            if body.as_bytes()[at] == b'$' && !math_shift {
                math_shift = true;
                at = skip(body, at + 1);
                continue;
            }
            let (command, end) = syntax::command_at(body, at)?;
            modifier = match command {
                "raggedright" | "RaggedRight" => Some(Justification::Left),
                "centering" | "Centering" => Some(Justification::Center),
                "raggedleft" | "RaggedLeft" => Some(Justification::Right),
                "arraybackslash" => modifier,
                _ => return None,
            };
            at = skip(body, end);
        }
        cursor = skip(body, content.end + 1);
    }
    let mut preamble = body[cursor..].trim_end();
    if math_shift {
        let suffix = preamble.rfind('<')?;
        let closing = group(preamble, skip(preamble, suffix + 1), b'{', b'}')?;
        if preamble[closing.clone()].trim() != "$" || closing.end + 1 != preamble.len() {
            return None;
        }
        preamble = &preamble[..suffix];
    }
    let columns = parse(preamble, &DeclaredTypes::default())?;
    let [style] = columns.as_slice() else {
        return None;
    };
    Some(LiteralColumn {
        arguments,
        style: modifier.map_or(*style, |align| CellStyle {
            justification: Some(align),
            ..CellStyle::default()
        }),
    })
}

fn option_alignment(source: &str) -> Result<Option<Justification>, ()> {
    let mut result = None;
    for option in parts(source).ok_or(())? {
        let option = option.trim();
        let (value, required) = match option.split_once('=') {
            Some((key, value)) if key.trim() == "halign" => (value.trim(), true),
            Some(_) => continue,
            None if option.contains('\\') => return Err(()),
            None => (option, false),
        };
        let value = if value.starts_with('{') {
            let body = group(value, 0, b'{', b'}').ok_or(())?;
            if skip(value, body.end + 1) != value.len() {
                return Err(());
            }
            value[body].trim()
        } else {
            value
        };
        result = match value {
            "l" | "j" => Some(Justification::Left),
            "c" => Some(Justification::Center),
            "r" => Some(Justification::Right),
            _ if required => return Err(()),
            _ => result,
        };
    }
    Ok(result)
}

pub fn parts(source: &str) -> Option<Vec<&str>> {
    let mut result = Vec::new();
    let mut start = 0;
    let mut cursor = 0;
    while cursor < source.len() {
        match source.as_bytes()[cursor] {
            b'{' | b'[' => {
                let open = source.as_bytes()[cursor];
                cursor =
                    group(source, cursor, open, if open == b'{' { b'}' } else { b']' })?.end + 1;
            }
            b',' => {
                result.push(&source[start..cursor]);
                cursor += 1;
                start = cursor;
            }
            b'%' => cursor = comment_end(source, cursor),
            b'\\' => {
                cursor = syntax::command_at(source, cursor)?.1;
            }
            _ => cursor += source[cursor..].chars().next()?.len_utf8(),
        }
    }
    result.push(&source[start..]);
    Some(result)
}

fn skip(source: &str, mut cursor: usize) -> usize {
    while cursor < source.len() {
        if source.as_bytes()[cursor].is_ascii_whitespace() {
            cursor += 1;
        } else if source.as_bytes()[cursor] == b'%' {
            cursor = comment_end(source, cursor);
        } else {
            break;
        }
    }
    cursor
}

fn comment_end(source: &str, cursor: usize) -> usize {
    source[cursor..]
        .find('\n')
        .map_or(source.len(), |n| cursor + n + 1)
}

fn group(source: &str, start: usize, open: u8, close: u8) -> Option<Range<usize>> {
    if source.as_bytes().get(start) != Some(&open) {
        return None;
    }
    let mut depth = 1usize;
    let mut cursor = start + 1;
    while cursor < source.len() {
        match source.as_bytes()[cursor] {
            b'\\' => cursor = syntax::command_at(source, cursor)?.1,
            b'%' => cursor = comment_end(source, cursor),
            byte if byte == open => {
                depth += 1;
                cursor += 1;
            }
            byte if byte == close => {
                depth -= 1;
                if depth == 0 {
                    return Some(start + 1..cursor);
                }
                cursor += 1;
            }
            b'{' if open == b'[' => cursor = group(source, cursor, b'{', b'}')?.end + 1,
            _ => cursor += source[cursor..].chars().next()?.len_utf8(),
        }
    }
    None
}
