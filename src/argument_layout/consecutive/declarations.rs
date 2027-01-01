//! Sparse argument columns for declarations with optional operands.

use super::{Row, RowSource};
use crate::alignment::DeclarationGroup;
use crate::source_analysis::SourceAnalysis;
use crate::source_model::{RuleOrigin, SourceModel};
use crate::{CompiledConfig, layout::environment_argument_range, syntax, wrap};
use std::ops::Range;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Classic,
    DocumentCommand,
    Theorem,
    Length,
    Counter,
    Metadata,
    Dimension,
}

impl Kind {
    const fn signature(self) -> &'static str {
        match self {
            Self::Classic => "moog",
            Self::DocumentCommand => "mgg",
            Self::Theorem => "gogo",
            Self::Metadata => "og",
            Self::Counter => "gg",
            Self::Length => "mg",
            Self::Dimension => unreachable!(),
        }
    }

    pub(super) const fn group(self) -> DeclarationGroup {
        match self {
            Self::Classic | Self::DocumentCommand => DeclarationGroup::Macros,
            Self::Theorem => DeclarationGroup::Theorems,
            Self::Length => DeclarationGroup::Lengths,
            Self::Counter => DeclarationGroup::Counters,
            Self::Metadata => DeclarationGroup::Metadata,
            Self::Dimension => DeclarationGroup::Dimensions,
        }
    }
}

pub(super) fn builtin_kind(
    name: &str,
    control: &str,
    at: usize,
    analysis: &SourceAnalysis<'_>,
    config: &CompiledConfig,
) -> Option<Kind> {
    let kind = match name {
        "newcommand" | "renewcommand" | "providecommand" | "DeclareRobustCommand" => Kind::Classic,
        "NewDocumentCommand"
        | "RenewDocumentCommand"
        | "ProvideDocumentCommand"
        | "DeclareDocumentCommand" => Kind::DocumentCommand,
        "newtheorem" => Kind::Theorem,
        "setlength" | "addtolength" => Kind::Length,
        "setcounter" | "addtocounter" => Kind::Counter,
        "title" | "subtitle" | "author" | "institute" | "date" => Kind::Metadata,
        "parindent" | "parskip" | "baselineskip" | "lineskip" | "lineskiplimit" | "textwidth"
        | "textheight" | "oddsidemargin" | "evensidemargin" | "topmargin" | "headheight"
        | "headsep" | "footskip" | "columnsep" | "columnseprule" | "tabcolsep" | "arraycolsep"
        | "arrayrulewidth" | "fboxsep" | "fboxrule" | "itemsep" | "parsep" | "topsep"
        | "partopsep" | "leftmargin" | "rightmargin" | "labelwidth" | "labelsep"
        | "mathsurround" | "hsize" | "vsize" => Kind::Dimension,
        _ => return None,
    };
    let settings = &config.config;
    if [name, control].iter().any(|&key| {
        settings.arguments.rules.contains_key(key)
            || settings.breaks.rules.contains_key(key)
            || settings.syntax.commands.contains_key(key)
            || analysis.declared_commands().contains(key)
    }) || analysis
        .model()
        .invocation_rule(at)
        .is_some_and(|rule| rule.origin != RuleOrigin::Builtin)
    {
        return None;
    }
    Some(kind)
}

pub(super) fn parse<'a>(
    input: &RowSource<'a>,
    kind: Kind,
    control: &str,
    end: usize,
    model: &SourceModel,
) -> Option<Row<'a>> {
    let RowSource {
        line,
        offset,
        indent,
        name,
    } = *input;
    let at = offset + indent.len();
    if (name != control && !matches!(kind, Kind::Classic | Kind::Theorem))
        || model.document().translation_in(offset..offset + line.len())
    {
        return None;
    }
    let mut fields = Vec::new();
    let mut cursor = end;
    if kind == Kind::Dimension {
        let (equals, value) = assignment(line, end)?;
        cursor = value.end;
        fields.extend([(1, equals), (2, value)]);
    } else {
        let signature = kind.signature();
        // The name is part of the first cell in macro and theorem definitions.
        let attached = matches!(kind, Kind::Classic | Kind::DocumentCommand | Kind::Theorem);
        let mut exact = model
            .invocation_argument_ranges_at(at)
            .map(|args| args.iter());
        for (index, slot) in signature.bytes().enumerate() {
            let next = line.len() - line[cursor..].trim_start_matches([' ', '\t']).len();
            if slot == b'o' && !line[next..].starts_with('[') {
                continue;
            }
            let range = environment_argument_range(line, next, line.len(), slot)?;
            if range.start != next || (slot == b'm' && !line[next..].starts_with(['{', '\\'])) {
                return None;
            }
            if let Some(args) = &mut exact
                && args.next()?.range != (offset + range.start..offset + range.end)
            {
                return None;
            }
            cursor = range.end;
            if index == 0 && attached {
                continue;
            }
            fields.push((index + usize::from(!attached), range));
        }
        if exact.is_some_and(|mut args| args.next().is_some()) {
            return None;
        }
        if kind == Kind::Theorem && (fields.len() > 2 || name != control && fields.len() != 1) {
            return None;
        }
        if matches!(kind, Kind::Classic | Kind::DocumentCommand) {
            let declaration = syntax::source_command_declaration(line, indent.len(), control, end)?;
            let body = &fields.last()?.1;
            if declaration.body != (body.start + 1..body.end - 1) {
                return None;
            }
        }
    }
    let tail = line[cursor..].trim_start_matches([' ', '\t']);
    if !tail.is_empty() && !tail.starts_with('%') {
        return None;
    }
    let mut row = Row {
        declaration: Some(kind),
        name,
        family: None,
        group_key: None,
        indent,
        signature: String::new(),
        slots: vec![0],
        cells: Vec::new(),
        gaps: Vec::new(),
    };
    let mut from = 0;
    for (slot, field) in fields {
        let left = line[..field.start].trim_end_matches([' ', '\t']).len();
        let gap = offset + left..offset + field.start;
        // An insertion directly before a protected replacement body is safe.
        let protected = model.protected_ranges();
        if gap.is_empty() {
            if super::super::protected_at(gap.start, protected)
                .is_some_and(|span| span.start < gap.start)
            {
                return None;
            }
        } else if syntax::overlaps(&gap, protected) {
            return None;
        }
        row.cells.push(&line[from..left]);
        row.gaps.push(gap);
        row.slots.push(slot);
        from = field.start;
    }
    row.cells.push(&line[from..]);
    Some(row)
}

// Accept only literal dimensions. Expressions, glue components and control
// sequences need a TeX scanner and must end the alignment run.
fn assignment(line: &str, end: usize) -> Option<(Range<usize>, Range<usize>)> {
    let rest = line[end..].trim_start_matches([' ', '\t']);
    let equals = line.len() - rest.len();
    let value = rest.strip_prefix('=')?.trim_start_matches([' ', '\t']);
    let start = line.len() - value.len();
    let literal = value.split([' ', '\t', '%']).next()?;
    let (number, unit) = literal.split_at_checked(literal.len().checked_sub(2)?)?;
    if !matches!(
        unit,
        "pt" | "bp" | "pc" | "cm" | "mm" | "in" | "dd" | "cc" | "sp" | "em" | "ex"
    ) {
        return None;
    }
    let digits = number.strip_prefix(['+', '-']).unwrap_or(number);
    if !digits.bytes().any(|b| b.is_ascii_digit())
        || !digits.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        || digits.matches('.').count() > 1
    {
        return None;
    }
    Some((equals..equals + 1, start..start + literal.len()))
}

pub(super) fn column_starts(
    rows: &[Row<'_>],
    kind: Kind,
    limit: usize,
    tab: usize,
) -> Option<Vec<usize>> {
    let tight = matches!(kind, Kind::Length | Kind::Counter)
        && rows
            .iter()
            .all(|row| row.name == rows[0].name && row.gaps[0].is_empty());
    // Missing options reserve their column only when another row uses it.
    let mut starts = vec![0; 4];
    let mut next = 0;
    for (slot, start) in starts.iter_mut().enumerate() {
        *start = next;
        let Some(width) = rows
            .iter()
            .filter_map(|row| {
                let index = row.slots.iter().position(|&id| id == slot)?;
                Some(wrap::display_width(row.cells[index], next, tab))
            })
            .max()
        else {
            continue;
        };
        if next + width > limit {
            return None;
        }
        next += width + usize::from(!(tight && slot == 0));
    }
    Some(starts)
}
