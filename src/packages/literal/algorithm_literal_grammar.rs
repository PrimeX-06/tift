//! Raw pseudocode bodies from the `algorithms` and `algorithmicx` packages.

use crate::source_analysis::SourceAnalysis;
use crate::{CompiledConfig, syntax};
use std::collections::BTreeMap;
use std::ops::Range;

pub(crate) const VERBATIM_ENVIRONMENTS: &[&str] = &[
    // algorithms/algorithmic.sty:123 and algorithmicx/algorithmicx.sty:74
    // both define `algorithmic` with one optional line-number frequency.
    // algpseudocode.sty loads algorithmicx and supplies the pseudocode commands
    // used inside this environment (algpseudocode.sty:28--29, 51--81).
    // algorithms/algorithm.sty:80--96 declares the `algorithm` float.
    // That float and algorithm2e environments stay on their own structural
    // paths; algorithm2e formatting remains in code_layout.rs.
    "algorithmic",
];

pub(crate) fn indent_lines(
    source: &str,
    config: &CompiledConfig,
    protected: &[Range<usize>],
    analysis: &SourceAnalysis<'_>,
) -> BTreeMap<usize, usize> {
    let mut result = BTreeMap::new();
    if config
        .config
        .syntax
        .environment_arguments
        .contains_key("algorithmic")
        || analysis.declared_environments().contains("algorithmic")
    {
        return result;
    }
    for block in syntax::verbatim_blocks_with_ranges(source, protected) {
        if block.name != "algorithmic" {
            continue;
        }
        let context = analysis.model().invocation_context_at(block.begin.start);
        let classic = context.has_package("algorithmic");
        if context.possibly_has_package("algorithmic") != classic
            || context.possibly_has_package("algpascal")
            || context.possibly_has_package("algc")
        {
            continue;
        }
        let start =
            crate::layout::signature_argument_ranges(source, block.body.clone(), "o".bytes())
                .last()
                .map_or(block.body.start, |arg| arg.end);
        let body = &source[start..block.body.end];
        if let Some(lines) = body_lines(
            body,
            config,
            context.has_package("algpseudocode"),
            classic,
            None,
            analysis,
        ) {
            result.extend(lines.into_iter().map(|(at, depth)| (start + at, depth)));
            result.insert(block.begin.start, 0);
            result.insert(block.end.start, 0);
        }
    }
    result
}

pub(crate) fn statement_breaks(
    source: &str,
    block: &syntax::SharedBlock,
    config: &CompiledConfig,
    analysis: &SourceAnalysis<'_>,
) -> Vec<Range<usize>> {
    let context = analysis.model().invocation_context_at(block.begin.start);
    let classic = context.has_package("algorithmic");
    if (!classic && !context.has_package("algpseudocode"))
        || context.possibly_has_package("algpascal")
        || context.possibly_has_package("algc")
        || config
            .config
            .syntax
            .environment_arguments
            .contains_key("algorithmic")
        || analysis.declared_environments().contains("algorithmic")
    {
        return Vec::new();
    }
    let start = crate::layout::signature_argument_ranges(source, block.body.clone(), "o".bytes())
        .last()
        .map_or(block.body.start, |arg| arg.end);
    let body = &source[start..block.body.end];
    let mut cuts = Vec::new();
    if body_lines(body, config, false, classic, Some(&mut cuts), analysis).is_none() {
        return Vec::new();
    }
    cuts.push(body.len());
    cuts.into_iter()
        .filter_map(|end| {
            let prefix = body[..end].trim_end_matches([' ', '\t']);
            (!prefix.ends_with('\n')).then_some(start + prefix.len()..start + end)
        })
        .collect()
}

fn body_lines(
    body: &str,
    config: &CompiledConfig,
    mut recognized: bool,
    classic: bool,
    mut cuts: Option<&mut Vec<usize>>,
    analysis: &SourceAnalysis<'_>,
) -> Option<Vec<(usize, usize)>> {
    let mut protected =
        syntax::protected_ranges_with_syntax(body, &config.config, &config.syntax).ok()?;
    protected.extend(crate::code_layout::math_ranges(body, &protected));
    let protected = crate::code_layout::merged(protected);
    let mut ranges = protected.iter().peekable();
    let mut lines = Vec::new();
    let mut stack = Vec::new();
    let mut braces = 0usize;
    let mut offset = 0;
    let mut option_end = 0;
    for line in body.split_inclusive('\n') {
        let end = offset + line.len();
        let first = offset + line.len() - line.trim_start_matches([' ', '\t']).len();
        let mut depth = stack.len() + 1;
        let editable = offset != 0
            && braces == 0
            && !line.trim().is_empty()
            && !syntax::is_protected(first, &protected);
        let mut pos = first;
        while pos < end {
            if pos < option_end {
                pos = end.min(option_end);
                continue;
            }
            while ranges.next_if(|r| r.end <= pos).is_some() {}
            if let Some(r) = ranges.peek().filter(|r| r.start <= pos) {
                pos = r.end.min(end);
                continue;
            }
            match body.as_bytes()[pos] {
                b'%' => break,
                b'{' => braces += 1,
                b'}' => braces = braces.checked_sub(1)?,
                b'\\' => {
                    let (name, next) = syntax::command_at(body, pos)?;
                    if let Some(finish) = syntax::primitive_data_end(body, name, next) {
                        pos = finish;
                        continue;
                    }
                    if braces == 0 {
                        if matches!(
                            name,
                            "begin" | "end" | "algstore" | "algrestore" | "alglanguage"
                        ) {
                            return None;
                        }
                        let canon = if classic {
                            match name {
                                "IF" => "If",
                                "ELSIF" => "ElsIf",
                                "ELSE" => "Else",
                                "ENDIF" => "EndIf",
                                "FOR" => "For",
                                "FORALL" => "ForAll",
                                "ENDFOR" => "EndFor",
                                "WHILE" => "While",
                                "ENDWHILE" => "EndWhile",
                                "LOOP" => "Loop",
                                "ENDLOOP" => "EndLoop",
                                "REPEAT" => "Repeat",
                                "UNTIL" => "Until",
                                "STATE" | "PRINT" | "RETURN" => "State",
                                "REQUIRE" => "Require",
                                "ENSURE" => "Ensure",
                                "INPUTS" => "Inputs",
                                "ENDINPUTS" => "EndInputs",
                                "OUTPUTS" => "Outputs",
                                "ENDOUTPUTS" => "EndOutputs",
                                "BODY" => "Body",
                                "ENDBODY" => "EndBody",
                                _ => "",
                            }
                        } else {
                            name
                        };
                        let close = match canon {
                            "If" => Some("EndIf"),
                            "For" | "ForAll" => Some("EndFor"),
                            "While" => Some("EndWhile"),
                            "Loop" => Some("EndLoop"),
                            "Repeat" => Some("Until"),
                            "Function" => Some("EndFunction"),
                            "Procedure" => Some("EndProcedure"),
                            "Inputs" => Some("EndInputs"),
                            "Outputs" => Some("EndOutputs"),
                            "Body" => Some("EndBody"),
                            _ => None,
                        };
                        let branch = matches!(canon, "Else" | "ElsIf");
                        let closer = matches!(
                            canon,
                            "EndIf"
                                | "EndFor"
                                | "EndWhile"
                                | "EndLoop"
                                | "Until"
                                | "EndFunction"
                                | "EndProcedure"
                                | "EndInputs"
                                | "EndOutputs"
                                | "EndBody"
                        );
                        if close.is_some()
                            || branch
                            || closer
                            || matches!(canon, "State" | "Statex" | "Require" | "Ensure")
                        {
                            if analysis.declared_commands().contains(name)
                                || config.config.syntax.commands.contains_key(name)
                            {
                                return None;
                            }
                            recognized |= classic || cuts.is_some();
                            if let Some(cuts) = cuts.as_deref_mut() {
                                cuts.push(pos);
                            }
                            if classic {
                                let after = crate::trivia::skip(body, next);
                                if body.as_bytes().get(after) == Some(&b'[') {
                                    option_end = syntax::balanced_end(body, after, b'[', b']')?;
                                }
                            }
                        }
                        if let Some(close) = close {
                            stack.push(close);
                            recognized = true;
                        } else if branch {
                            if stack.last() != Some(&"EndIf") {
                                return None;
                            }
                            if pos == first {
                                depth -= 1;
                            }
                        } else if closer {
                            if stack.pop() != Some(canon) {
                                return None;
                            }
                            if pos == first {
                                depth -= 1;
                            }
                        } else if classic
                            && canon.is_empty()
                            && name.bytes().all(|b| b.is_ascii_uppercase())
                            && !matches!(name, "COMMENT" | "GLOBALS")
                        {
                            return None;
                        }
                    }
                    pos = next;
                    continue;
                }
                _ => {}
            }
            pos += body[pos..].chars().next()?.len_utf8();
        }
        if editable {
            lines.push((first, depth));
        }
        offset = end;
    }
    (recognized && stack.is_empty() && braces == 0).then_some(lines)
}
