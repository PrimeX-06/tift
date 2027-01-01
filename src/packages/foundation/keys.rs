//! l3keys, kvoptions and expression-condition command boundaries.

use std::collections::BTreeMap;
use std::ops::Range;

use crate::config::CommandRule;
use crate::{syntax, trivia};

pub fn command_signature(name: &str) -> Option<&'static str> {
    if matches!(name, "ProcessKeyvalOptions*" | "ProcessLocalKeyvalOptions*") {
        return Some("");
    }
    Some(match name.trim_end_matches('*') {
        "keys_set_known:nnN"
        | "keys_set_filter:nnn"
        | "keys_set_groups:nnn"
        | "ifthenelse"
        | "ifboolexpr" => "mmm",
        "SetupKeyvalOptions" => "m",
        "ProcessKeyvalOptions" | "ProcessLocalKeyvalOptions" => "o",
        "DeclareBoolOption" | "DeclareStringOption" => "om",
        "define@key" => "mmom",
        "keys_define:nn"
        | "keys_set:nn"
        | "keys_set:nV"
        | "keys_set:ne"
        | "keys_set:no"
        | "DeclareComplementaryOption"
        | "DeclareVoidOption"
        | "setkeys" => "mm",
        "ifboolKV" => "ommm",
        "newtest" => "mom",
        "RequirePDFTeX" | "RequireXeTeX" | "RequireLuaTeX" | "RequirepTeX" | "RequireupTeX"
        | "RequirepTeXng" | "RequireVTeX" | "RequireAleph" | "RequireLuaHBTeX" | "RequireHINT"
        | "RequireeTeX" | "RequireTUTeX" => "",
        _ => return None,
    })
}

pub fn setting_command(name: &str) -> bool {
    matches!(
        name,
        "keys_set:nn"
            | "keys_set:nV"
            | "keys_set:ne"
            | "keys_set:no"
            | "keys_set_known:nnN"
            | "keys_set_filter:nnn"
            | "keys_set_groups:nnn"
    )
}

pub(super) fn add_command_rules(commands: &mut BTreeMap<String, CommandRule>) {
    for name in [
        "keys_define:nn",
        "keys_set:nn",
        "keys_set:nV",
        "keys_set:ne",
        "keys_set:no",
        "keys_set_known:nnN",
        "keys_set_filter:nnn",
        "keys_set_groups:nnn",
        "SetupKeyvalOptions",
        "ProcessKeyvalOptions",
        "ProcessLocalKeyvalOptions",
        "DeclareBoolOption",
        "DeclareStringOption",
        "DeclareComplementaryOption",
        "DeclareVoidOption",
        "define@key",
        "setkeys",
        "ifthenelse",
        "ifboolexpr",
        "ifboolKV",
        "newtest",
        "RequirePDFTeX",
        "RequireXeTeX",
        "RequireLuaTeX",
        "RequirepTeX",
        "RequireupTeX",
        "RequirepTeXng",
        "RequireVTeX",
        "RequireAleph",
        "RequireLuaHBTeX",
        "RequireHINT",
        "RequireeTeX",
        "RequireTUTeX",
    ] {
        let signature = command_signature(name).expect("registered key command");
        commands.entry(name.into()).or_insert_with(|| CommandRule {
            arguments: Some(signature.bytes().filter(|byte| *byte == b'm').count()),
            optional_arguments: signature.contains('o'),
            ..Default::default()
        });
    }
}

fn arguments(source: &str, end: usize, shape: &str) -> Option<Vec<Range<usize>>> {
    let ranges = crate::layout::signature_argument_ranges(source, end..source.len(), shape.bytes());
    (ranges
        .iter()
        .filter(|range| source.as_bytes()[range.start] != b'[')
        .count()
        == shape.bytes().filter(|byte| *byte == b'm').count())
    .then_some(ranges)
}

/// Settings, defaults and expression tests are data; executable branches stay
/// visible.
pub fn command_header_end(source: &str, name: &str, end: usize) -> Option<usize> {
    let base = name.trim_end_matches('*');
    let ranges = arguments(source, end, command_signature(name)?)?;
    match base {
        "keys_define:nn" | "ifthenelse" | "ifboolexpr" => ranges.first().map(|range| range.end),
        "ifboolKV" => ranges
            .get(usize::from(
                source.as_bytes()[ranges.first()?.start] == b'[',
            ))
            .map(|range| range.end),
        "setkeys" | "RequirePDFTeX" | "RequireXeTeX" | "RequireLuaTeX" | "RequirepTeX"
        | "RequireupTeX" | "RequirepTeXng" | "RequireVTeX" | "RequireAleph" | "RequireLuaHBTeX"
        | "RequireHINT" | "RequireeTeX" | "RequireTUTeX" => None,
        "keys_set_known:nnN" => ranges.get(1).map(|range| range.end),
        "ProcessKeyvalOptions" if name.ends_with('*') => None,
        _ => ranges.last().map(|range| range.end),
    }
}

/// Split only top-level commas. Nested groups, control symbols and comments
/// retain their exact bytes and do not become key boundaries.
pub fn definition_entries(source: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut start = 0;
    let mut cursor = 0;
    while cursor < source.len() {
        match source.as_bytes()[cursor] {
            b'%' => {
                cursor = source[cursor..]
                    .find('\n')
                    .map_or(source.len(), |offset| cursor + offset + 1);
            }
            b'\\' => cursor = syntax::command_at(source, cursor).map_or(cursor + 1, |(_, end)| end),
            b'{' => {
                cursor = syntax::balanced_end(source, cursor, b'{', b'}').unwrap_or(source.len());
            }
            b',' => {
                ranges.push(start..cursor + 1);
                cursor += 1;
                start = cursor;
            }
            _ => {
                cursor += source[cursor..]
                    .chars()
                    .next()
                    .expect("source character")
                    .len_utf8();
            }
        }
    }
    if start < source.len() {
        ranges.push(start..source.len());
    }
    ranges
}

fn top_level_controls(text: &str) -> impl Iterator<Item = (&str, usize)> {
    use crate::lexical_index::{SourceTokenKind, SourceTokens};

    let mut depth = 0usize;
    SourceTokens::new(text, &[]).filter_map(move |token| {
        match token.kind {
            SourceTokenKind::OpenGroup => depth += 1,
            SourceTokenKind::CloseGroup => depth = depth.saturating_sub(1),
            SourceTokenKind::Control if depth == 0 => return token.control(text),
            _ => {}
        }
        None
    })
}

fn closes_group_in_hook(branch: &str) -> bool {
    if !branch.contains(r"\bgroup") || !branch.contains(r"\egroup") {
        return false;
    }
    let mut groups = 0isize;
    let mut deferred = 0isize;
    let mut skip_to = 0;
    for (name, end) in top_level_controls(branch) {
        if end <= skip_to {
            continue;
        }
        match name {
            "bgroup" => groups += 1,
            "egroup" if groups == 0 => return false,
            "egroup" => groups -= 1,
            "preto" | "appto" => {
                let Some(args) = arguments(branch, end, "mm") else {
                    return false;
                };
                skip_to = args[1].end;
                let hook = &branch[args[1].clone()];
                let body = hook
                    .strip_prefix('{')
                    .and_then(|text| text.strip_suffix('}'));
                for (control, _) in top_level_controls(body.unwrap_or(hook)) {
                    match control {
                        "egroup" => deferred += 1,
                        "bgroup" => deferred -= 1,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    groups > 0 && groups == deferred
}

/// Literal property values are delayed definition data. Their braces are
/// included so arbitrary TeX bodies cannot alter the surrounding parser scope.
pub fn delayed_ranges(source: &str, name: &str, end: usize) -> Vec<Range<usize>> {
    if matches!(name, "ifthenelse" | "ifboolexpr") {
        return arguments(source, end, "mmm")
            .unwrap_or_default()
            .into_iter()
            .skip(1)
            .filter(|range| {
                source.as_bytes()[range.start] == b'{'
                    && closes_group_in_hook(&source[range.start + 1..range.end - 1])
            })
            .collect();
    }
    // PGF stores the function body for later expansion. Its group can be
    // closed by a helper when the function runs. TikZ graph activations
    // likewise register literal tokens, including raw math shifts.
    if matches!(
        name.trim_end_matches('*'),
        "pgfmathdeclarefunction" | "tikz@lib@prepare@active"
    ) {
        return arguments(source, end, "mmm").unwrap_or_default();
    }
    if matches!(
        name,
        "tikzset" | "pgfkeys" | "pgfqkeys" | "tcbset" | "tcbinputlisting" | "forestset" | "gtrset"
    ) {
        let shape = if name == "pgfqkeys" { "mm" } else { "m" };
        let Some(args) = arguments(source, end, shape) else {
            return Vec::new();
        };
        let Some(body) = args
            .last()
            .filter(|range| source.as_bytes()[range.start] == b'{')
        else {
            return Vec::new();
        };
        let body = body.start + 1..body.end - 1;
        let mut ranges = Vec::new();
        for entry in definition_entries(&source[body.clone()]) {
            let text = &source[body.start + entry.start..body.start + entry.end];
            let Some(equal) = text.find('=') else {
                continue;
            };
            let key = text[..equal].trim();
            if matches!(name, "tcbset" | "tcbinputlisting") && key == "minted options"
                || key.contains("/.style")
                || key.contains("/.code")
                || key.contains("/.append code")
                || key.contains("/.prepend code")
            {
                let start = trivia::skip(source, body.start + entry.start + equal + 1);
                let finish = body.start + entry.end;
                // Read every group in handlers such as .style args={#1}{...}.
                let mut cursor = start;
                while source.as_bytes().get(cursor) == Some(&b'{') {
                    let Some(end) = syntax::balanced_end(source, cursor, b'{', b'}') else {
                        break;
                    };
                    if end > finish {
                        break;
                    }
                    ranges.push(cursor..end);
                    cursor = trivia::skip(source, end);
                }
            }
        }
        return ranges;
    }
    if name == "keys_define:nn" {
        return l3keys_definition_values(source, end);
    }
    Vec::new()
}

fn l3keys_definition_values(source: &str, end: usize) -> Vec<Range<usize>> {
    let Some(args) = arguments(source, end, "mm") else {
        return Vec::new();
    };
    if args
        .iter()
        .any(|range| source.as_bytes()[range.start] != b'{')
    {
        return Vec::new();
    }
    let body = args[1].start + 1..args[1].end - 1;
    let mut ranges = Vec::new();
    for entry in definition_entries(&source[body.clone()]) {
        let mut cursor = body.start + entry.start;
        let limit = body.start + entry.end;
        while cursor < limit {
            if source.as_bytes()[cursor] == b'%' {
                cursor = trivia::skip_until(source, cursor, limit);
            } else if source.as_bytes()[cursor] == b'=' {
                let start = trivia::skip_until(source, cursor + 1, limit);
                if source.as_bytes().get(start) == Some(&b'{')
                    && let Some(end) = syntax::balanced_end(source, start, b'{', b'}')
                    && end <= limit
                {
                    ranges.push(start..end);
                }
                break;
            } else if let Some((_, end)) = syntax::command_at(source, cursor) {
                cursor = end;
            } else {
                cursor += source[cursor..]
                    .chars()
                    .next()
                    .expect("source character")
                    .len_utf8();
            }
        }
    }
    ranges
}

metadata_from_lookup!(command_signature);
