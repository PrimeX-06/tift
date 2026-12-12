//! Literal headers of common table environments.
//!
//! Signatures describe arguments before the table body: `o` skips ordinary
//! whitespace before a bracket option, `O` requires token adjacency, and `m`
//! consumes one mandatory TeX argument. Environment names are exact.

pub fn context_command_signature(
    _: &str,
    name: &str,
    _: usize,
    context: &crate::packages::InvocationContext<'_>,
) -> Option<&'static str> {
    if !context.has_package("ctable") {
        return None;
    }
    match name {
        "ctable" => Some("ommm"),
        "setupctable" => Some("m"),
        _ => None,
    }
}

pub fn context_command_data_ranges(
    source: &str,
    name: &str,
    cursor: usize,
    context: &crate::packages::InvocationContext<'_>,
) -> Option<Vec<std::ops::Range<usize>>> {
    let shape = context_command_signature(source, name, cursor, context)?;
    Some(
        crate::syntax::arguments::domain_ranges(
            source,
            cursor,
            shape,
            if name == "ctable" { "UUTT" } else { "U" },
        )
        .unwrap_or_default(),
    )
}

/// ctable.sty:206 reads [settings]{preamble}{notes}{table body}.
/// Only literal groups provide a table extent that can be laid out safely.
pub fn ctable_arguments(source: &str, cursor: usize) -> Option<Vec<std::ops::Range<usize>>> {
    let arguments = crate::layout::signature_argument_ranges(
        source,
        cursor..source.len(),
        b"ommm".iter().copied(),
    );
    let mandatory = arguments
        .iter()
        .filter(|range| source.as_bytes()[range.start] == b'{')
        .count();
    (mandatory == 3).then_some(arguments)
}

pub fn ctable_available(
    at: usize,
    config: &crate::Config,
    analysis: &crate::source_analysis::SourceAnalysis<'_>,
) -> bool {
    analysis
        .model()
        .invocation_context_at(at)
        .has_package("ctable")
        && ["ctable", "FL", "ML", "LL", "NN"].iter().all(|name| {
            !analysis.declared_commands().contains(*name)
                && !config.syntax.commands.contains_key(*name)
                && !config.arguments.rules.contains_key(*name)
                && !config.breaks.rules.contains_key(*name)
                && !config
                    .protect
                    .commands
                    .iter()
                    .any(|command| command == name)
        })
}

pub const ALIGNMENT_ENVIRONMENTS: &[&str] = &[
    "tabular",
    "spreadtab",
    "tabu",
    "longtabu",
    "tabular*",
    "array",
    "+array",
    "tabularx",
    "tabulary",
    "longtable",
    "xltabular",
    "xtabular",
    "xtabular*",
    "mpxtabular",
    "mpxtabular*",
    "supertabular",
    "supertabular*",
    "mpsupertabular",
    "mpsupertabular*",
    "tblr",
    "longtblr",
    "talltblr",
    "booktabs",
    "longtabs",
    "talltabs",
    "NiceTabular",
    "NiceTabularX",
    "NiceTabular*",
];

pub fn header_signature(name: &str) -> Option<&'static str> {
    Some(match name {
        // Width precedes the placement option and column preamble.
        "tabular*" | "tabularx" | "tabulary" | "xtabular*" | "mpxtabular*" | "supertabular*"
        | "mpsupertabular*" => "mom",
        // xltabular consumes placement, then forwards width/columns to tabularx.
        "xltabular" => "omm",
        // spreadtab.sty takes settings and one group containing the backend header.
        "spreadtab"
        // array.sty: \@array[#1]#2; longtable.sty: \LT@array[#1]#2.
        // xtab/supertabular likewise read a placement option before columns.
        | "tabular" | "tabu" | "longtabu" | "array" | "longtable" | "xtabular" | "mpxtabular"
        | "supertabular" | "mpsupertabular"
        // tabularray's NewTblrEnviron uses { O{} m +b }. The mandatory inner
        // options include colspec; brackets after them belong to the first cell.
        | "tblr" | "longtblr" | "talltblr" | "booktabs" | "longtabs" | "talltabs"
        // tabularray's amsmath library uses the same inner-option header.
        | "+array" => "om",
        // nicematrix's trailing !O option is tight; spaced brackets are data.
        "NiceTabular" => "omO",
        "NiceTabularX" | "NiceTabular*" => "momO",
        _ => return None,
    })
}

pub fn is_table(name: &str) -> bool {
    header_signature(name).is_some()
}

/// These environments use tabularray's ordered inner cell/row/column keys.
pub fn is_tabularray(name: &str) -> bool {
    matches!(
        name,
        "tblr"
            | "longtblr"
            | "talltblr"
            | "booktabs"
            | "longtabs"
            | "talltabs"
            | "+array"
            | "+matrix"
            | "+bmatrix"
            | "+Bmatrix"
            | "+pmatrix"
            | "+vmatrix"
            | "+Vmatrix"
            | "+cases"
    )
}

/// Tables whose surrounding paragraph may require adjacent box boundaries.
/// The mathematical array has its own math-context boundary handling.
pub fn is_box(name: &str) -> bool {
    is_table(name) && !matches!(name, "array" | "+array")
}

/// Zero-based position in the header signature of the column preamble.
/// For tabularray this is the entire inner-option argument containing colspec.
pub fn column_spec_slot(name: &str) -> Option<usize> {
    if name == "spreadtab" {
        // The backend name, width, placement and columns can share this group.
        return None;
    }
    header_signature(name)?.rfind('m')
}

/// tabu.sty:639--670 reads a TeX dimension after `to`/`spread`, then
/// placement and the braced preamble. Width expressions remain opaque;
/// expansion-dependent arguments or missing terminators have no safe extent.
pub fn tabu_column_spec(
    source: &str,
    body: std::ops::Range<usize>,
) -> Option<std::ops::Range<usize>> {
    let skip = |cursor| crate::trivia::skip_until(source, cursor, body.end);
    let mut cursor = skip(body.start);
    let tail = &source[cursor..body.end];
    if tail.starts_with("to") || tail.starts_with("spread") {
        cursor += if tail.starts_with("to") { 2 } else { 6 };
        cursor = skip(cursor);
        cursor = tabu_dimension_end(source, cursor, body.end)?;
        cursor = skip(cursor);
    }
    if source.as_bytes().get(cursor) == Some(&b'[') {
        cursor = crate::syntax::balanced_end(source, cursor, b'[', b']')?;
        if cursor > body.end {
            return None;
        }
        cursor = skip(cursor);
    }
    let end = crate::syntax::balanced_end(source, cursor, b'{', b'}')?;
    (end <= body.end).then_some(cursor..end)
}

fn tabu_dimension_end(source: &str, start: usize, limit: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    if let Some(("dimexpr", end)) = crate::syntax::command_at(source, start) {
        let mut cursor = end;
        while cursor < limit && cursor - start <= 1024 {
            cursor = crate::trivia::skip_until(source, cursor, limit);
            if let Some((command, end)) = crate::syntax::command_at(source, cursor) {
                if command == "relax" {
                    return Some(end);
                }
                if !command.bytes().all(|byte| byte.is_ascii_alphabetic()) {
                    return None;
                }
                cursor = end;
            } else if bytes
                .get(cursor)
                .is_some_and(|byte| byte.is_ascii_alphanumeric() || b".+-*/()".contains(byte))
            {
                cursor += 1;
            } else {
                return None;
            }
        }
        return None;
    }
    let mut cursor = start;
    if bytes.get(cursor).is_some_and(|byte| b"+-".contains(byte)) {
        cursor += 1;
    }
    let number_start = cursor;
    let mut point = false;
    while cursor < limit {
        match bytes[cursor] {
            b'0'..=b'9' => cursor += 1,
            b'.' | b',' if !point => {
                point = true;
                cursor += 1;
            }
            _ => break,
        }
    }
    let number = source[number_start..cursor]
        .bytes()
        .any(|byte| byte.is_ascii_digit());
    cursor = crate::trivia::skip_until(source, cursor, limit);
    if let Some((command, end)) = crate::syntax::command_at(source, cursor) {
        return (matches!(
            command,
            "linewidth"
                | "textwidth"
                | "columnwidth"
                | "hsize"
                | "vsize"
                | "textheight"
                | "paperwidth"
                | "paperheight"
                | "columnsep"
                | "tabcolsep"
                | "arraycolsep"
                | "baselineskip"
                | "linegoal"
        ) && end <= limit)
            .then_some(end);
    }
    if !number {
        return None;
    }
    let unit_end = cursor.checked_add(2)?;
    if unit_end <= limit
        && matches!(
            &bytes[cursor..unit_end],
            b"pt" | b"pc" | b"in" | b"bp" | b"cm" | b"mm" | b"dd" | b"cc" | b"sp" | b"ex" | b"em"
        )
    {
        Some(unit_end)
    } else {
        None
    }
}

/// A built-in nicematrix environment is eligible only when its name and
/// arguments have not been replaced or shadowed by document/config rules.
fn builtin_nicematrix_environment(
    env: &crate::syntax::SharedBlock,
    declared: &std::collections::HashSet<String>,
    config: &crate::Config,
) -> bool {
    env.kind == crate::syntax::BlockKind::Environment
        && env.name.contains("Nice")
        && crate::packages::is_alignment_environment(&env.name)
        && !declared.contains(env.name.as_str())
        && !config
            .syntax
            .environment_arguments
            .contains_key(env.name.as_str())
}

/// Direct children only: a marker in a grouped cell or a nested environment
/// belongs to that scope. Both alignment and indentation use the same boundary.
pub fn code_after_markers(
    blocks: &[crate::syntax::SharedBlock],
    config: &crate::Config,
    analysis: &crate::source_analysis::SourceAnalysis<'_>,
) -> Vec<(usize, usize)> {
    use crate::syntax::BlockKind;
    if config.syntax.commands.contains_key("CodeAfter")
        || analysis.declared_commands().contains("CodeAfter")
    {
        return Vec::new();
    }
    let declared = analysis.declared_environments();
    blocks
        .iter()
        .enumerate()
        .filter_map(|(i, block)| {
            let parent = block.parent?;
            let env = &blocks[parent];
            (block.kind == BlockKind::Command
                && block.name == "CodeAfter"
                && builtin_nicematrix_environment(env, declared, config))
            .then_some((i, parent))
        })
        .collect()
}

/// `nicematrix` starts its aligned cell data after `\Body` when `\CodeBefore`
/// is present. Return only direct, unshadowed markers inside built-in matrix
/// environments so code in nested groups keeps its ordinary meaning.
pub fn code_before_body_markers(
    source: &str,
    blocks: &[crate::syntax::SharedBlock],
    config: &crate::Config,
    analysis: &crate::source_analysis::SourceAnalysis<'_>,
) -> Vec<(usize, usize)> {
    use crate::syntax::BlockKind;
    if ["CodeBefore", "Body"].iter().any(|name| {
        config.syntax.commands.contains_key(*name) || analysis.declared_commands().contains(*name)
    }) {
        return Vec::new();
    }
    let declared = analysis.declared_environments();
    let mut code_before_start = std::collections::HashMap::new();
    for block in blocks {
        let Some(parent) = block.parent else {
            continue;
        };
        let env = &blocks[parent];
        if block.kind == BlockKind::Command
            && block.name == "CodeBefore"
            && builtin_nicematrix_environment(env, declared, config)
        {
            code_before_start
                .entry(parent)
                .and_modify(|start: &mut usize| *start = (*start).min(block.begin.start))
                .or_insert(block.begin.start);
        }
    }
    blocks
        .iter()
        .enumerate()
        .filter_map(|(i, block)| {
            let parent = block.parent?;
            let env = &blocks[parent];
            (block.kind == BlockKind::Command
                && block.name == "Body"
                && builtin_nicematrix_environment(env, declared, config)
                && code_before_start
                    .get(&parent)
                    .is_some_and(|start| *start < block.begin.start))
            .then(|| {
                let marker_end = block.begin.end;
                let line_start = source[..block.begin.start]
                    .rfind('\n')
                    .map_or(0, |at| at + 1);
                let line_end = crate::syntax::line_end(source, block.begin.start);
                let data_start = if source[line_start..block.begin.start]
                    .trim_matches([' ', '\t'])
                    .is_empty()
                    && source[marker_end..line_end]
                        .trim_matches([' ', '\t', '\r', '\n'])
                        .is_empty()
                {
                    line_end
                } else {
                    marker_end
                };
                (i, parent, data_start)
            })
            .map(|(_, parent, start)| (parent, start))
        })
        .collect()
}
