//! Expl3 static argument, storage-read, and declaration semantics catalog.
//!
//! Records only static shapes verified against kernel definitions; it does not
//! expand dynamic names or infer runtime behavior from unknown replacement content.

use std::ops::Range;

use crate::{syntax, trivia};

pub fn split_name(name: &str) -> Option<(&str, &str)> {
    let (base, signature) = name.rsplit_once(':')?;
    (!base.is_empty()
        && base
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'@'))
        && signature
            .bytes()
            .all(|byte| b"NncVvofxeTFpwD".contains(&byte)))
    .then_some((base, signature))
}

pub fn is_function_name(name: &str) -> bool {
    split_name(name).is_some()
}

fn has_signature(base: &str, signature: &str, candidates: &[&str]) -> bool {
    candidates.contains(&signature) && !base.is_empty()
}

/// Returns whether an argument is a code-execution slot that should use separate code formatting.
pub fn is_code_argument(base: &str, signature: &str, slot: usize, argument_count: usize) -> bool {
    let Some(kind) = signature.as_bytes().get(slot).copied() else {
        return false;
    };
    if matches!(kind, b'T' | b'F') {
        return true;
    }

    let code_slot = match base {
        "str_case" | "str_case_e" | "tl_case" | "int_case" | "dim_case"
            if has_signature(
                base,
                signature,
                &[
                    "nn", "nnT", "nnF", "nnTF", "Nn", "NnT", "NnF", "NnTF", "Vn", "VnT", "VnF",
                    "VnTF", "en", "enT", "enF", "enTF", "nV", "nVT", "nVF", "nVTF", "ne", "neT",
                    "neF", "neTF", "nv", "nvT", "nvF", "nvTF",
                ],
            ) =>
        {
            Some(1)
        }
        "tl_case" if matches!(signature, "cn" | "cnT" | "cnF" | "cnTF") => Some(1),
        "bool_case" | "bool_case_true" if matches!(signature, "n" | "nT" | "nF" | "nTF") => Some(0),
        "hook_gput_code" | "hook_gput_code_with_args" if signature == "nnn" => Some(2),
        "hook_gput_next_code" | "hook_gput_next_code_with_args" if signature == "nn" => Some(1),
        "exp_args" if signature.starts_with('N') => Some(0),
        "reverse_if" if signature == "N" => Some(0),
        "tl_map_inline" | "tl_map_tokens" | "str_map_inline" | "str_map_tokens"
            if matches!(signature, "nn" | "Nn" | "cn") =>
        {
            Some(1)
        }
        "tl_map_variable" | "str_map_variable" if matches!(signature, "nNn" | "NNn" | "cNn") => {
            Some(2)
        }
        "seq_map_inline" | "seq_map_tokens" if matches!(signature, "Nn" | "cn") => Some(1),
        "clist_map_inline" | "clist_map_tokens" if matches!(signature, "Nn" | "cn" | "nn") => {
            Some(1)
        }
        "seq_map_variable" if matches!(signature, "NNn" | "Ncn" | "cNn" | "ccn") => Some(2),
        "clist_map_variable" if matches!(signature, "NNn" | "cNn" | "nNn") => Some(2),
        "prop_map_inline" | "prop_map_tokens" if matches!(signature, "Nn" | "cn") => Some(1),
        "seq_map_indexed_inline" | "ior_map_inline" | "ior_str_map_inline" if signature == "Nn" => {
            Some(1)
        }
        "int_step_inline" if matches!(signature, "nn" | "nnn" | "nnnn") => {
            Some(argument_count.saturating_sub(1))
        }
        "dim_step_inline" | "fp_step_inline" if signature == "nnnn" => Some(3),
        "int_step_variable" if matches!(signature, "nNn" | "nnNn" | "nnnNn") => {
            Some(argument_count.saturating_sub(1))
        }
        "dim_step_variable" | "fp_step_variable" if signature == "nnnNn" => Some(4),
        "bool_while_do" | "bool_until_do" | "bool_do_while" | "bool_do_until"
            if matches!(signature, "Nn" | "cn" | "nn") =>
        {
            Some(argument_count.saturating_sub(1))
        }
        "int_while_do" | "int_until_do" | "int_do_while" | "int_do_until" | "dim_while_do"
        | "dim_until_do" | "dim_do_while" | "dim_do_until" | "fp_while_do" | "fp_until_do"
        | "fp_do_while" | "fp_do_until"
            if matches!(signature, "nn" | "nNnn") =>
        {
            Some(if signature == "nn" { 1 } else { 3 })
        }
        "bool_lazy_and" | "bool_lazy_or" if matches!(signature, "nn" | "nnT" | "nnF" | "nnTF") => {
            return slot < 2 || matches!(kind, b'T' | b'F');
        }
        "bool_lazy_all" | "bool_lazy_any" if matches!(signature, "n" | "nT" | "nF" | "nTF") => {
            Some(0)
        }
        "cs_new"
        | "cs_set"
        | "cs_gset"
        | "cs_new_protected"
        | "cs_set_protected"
        | "cs_gset_protected"
        | "cs_new_nopar"
        | "cs_set_nopar"
        | "cs_gset_nopar"
        | "cs_new_protected_nopar"
        | "cs_set_protected_nopar"
        | "cs_gset_protected_nopar"
        | "prg_new_conditional"
        | "prg_set_conditional"
        | "prg_gset_conditional"
        | "prg_new_protected_conditional"
        | "prg_set_protected_conditional"
        | "prg_gset_protected_conditional"
            if definition_shape(base, signature).is_some() =>
        {
            Some(argument_count.saturating_sub(1))
        }
        _ => None,
    };
    code_slot == Some(slot)
}

/// Returns the syntax shape of a static declaration command; unknown variants are excluded from the definition reader.
#[derive(Clone, Copy)]
struct DefinitionShape {
    target_kind: u8,
    parameter_text: bool,
    conditional_forms: bool,
}

fn definition_shape(base: &str, variant: &str) -> Option<DefinitionShape> {
    let target_kind = match base {
        "cs_new"
        | "cs_set"
        | "cs_gset"
        | "cs_new_protected"
        | "cs_set_protected"
        | "cs_gset_protected"
        | "cs_new_nopar"
        | "cs_set_nopar"
        | "cs_gset_nopar"
        | "cs_new_protected_nopar"
        | "cs_set_protected_nopar"
        | "cs_gset_protected_nopar" => match variant {
            "Nn" | "Ne" | "Nx" | "Npn" | "Npe" | "Npx" => b'N',
            "cn" | "ce" | "cx" | "cpn" | "cpe" | "cpx" => b'c',
            _ => return None,
        },
        "prg_new_conditional"
        | "prg_new_protected_conditional"
        | "prg_set_conditional"
        | "prg_set_protected_conditional"
        | "prg_gset_conditional"
        | "prg_gset_protected_conditional" => match variant {
            "Npnn" | "Nnn" => b'N',
            _ => return None,
        },
        _ => return None,
    };
    Some(DefinitionShape {
        target_kind,
        parameter_text: variant.contains('p'),
        conditional_forms: base.starts_with("prg_") && variant.ends_with("nn"),
    })
}

pub fn definition_variant(command: &str) -> Option<&str> {
    let (base, variant) = split_name(command)?;
    definition_shape(base, variant)?;
    Some(variant)
}

struct DefinitionParts {
    target: Option<String>,
    parameter_text: Option<Range<usize>>,
    body: Range<usize>,
}

fn definition_parts(source: &str, command: &str, end: usize) -> Option<DefinitionParts> {
    let (base, variant) = split_name(command)?;
    let shape = definition_shape(base, variant)?;
    let mut cursor = trivia::skip(source, end);
    let target = if shape.target_kind == b'N' {
        let (name, finish) = syntax::command_at(source, cursor)?;
        cursor = finish;
        Some(name.to_owned())
    } else {
        let target = crate::layout::signature_argument_ranges(
            source,
            cursor..source.len(),
            std::iter::once(b'm'),
        )
        .into_iter()
        .next()?;
        cursor = target.end;
        let bytes = source.as_bytes();
        (bytes.get(target.start) == Some(&b'{') && target.end > target.start + 1)
            .then(|| source[target.start + 1..target.end - 1].trim())
            .filter(|name| split_name(name).is_some())
            .map(str::to_owned)
    };
    cursor = trivia::skip(source, cursor);
    let parameter_text = if shape.parameter_text {
        let start = cursor;
        cursor = syntax::parameter_text_end(source, cursor)?;
        Some(start..cursor)
    } else {
        None
    };
    cursor = trivia::skip(source, cursor);
    if shape.conditional_forms {
        cursor = syntax::balanced_end(source, cursor, b'{', b'}')?;
        cursor = trivia::skip(source, cursor);
    }
    let body = cursor..syntax::balanced_end(source, cursor, b'{', b'}')?;
    Some(DefinitionParts {
        target,
        parameter_text,
        body,
    })
}

pub fn definition_body(source: &str, command: &str, end: usize) -> Option<Range<usize>> {
    definition_parts(source, command, end).map(|parts| parts.body)
}

fn expl_syntax_active_at(source: &str, limit: usize) -> bool {
    let mut cursor = 0;
    let mut active = false;
    while cursor < limit {
        match source.as_bytes()[cursor] {
            b'%' => {
                cursor = source[cursor..]
                    .find('\n')
                    .map_or(source.len(), |offset| cursor + offset + 1);
            }
            b'\\' => {
                let Some((name, finish)) = syntax::command_at(source, cursor) else {
                    cursor += 1;
                    continue;
                };
                if let Some(data_end) = syntax::delayed_data_end(source, name, finish)
                    .or_else(|| stored_arguments(source, name, finish).map(|argument| argument.end))
                    .filter(|&data_end| data_end > finish)
                {
                    cursor = data_end;
                    continue;
                }
                match name {
                    "ExplSyntaxOn" => active = true,
                    "ExplSyntaxOff" => active = false,
                    "ProvidesExplPackage" | "ProvidesExplClass" | "ProvidesExplFile" => {
                        active = true;
                        cursor = finish;
                        for _ in 0..4 {
                            let argument = trivia::skip(source, cursor);
                            let Some(argument_end) =
                                syntax::balanced_end(source, argument, b'{', b'}')
                            else {
                                break;
                            };
                            cursor = argument_end;
                        }
                        continue;
                    }
                    _ => (),
                }
                cursor = finish;
            }
            _ => {
                let Some(character) = source[cursor..].chars().next() else {
                    break;
                };
                cursor += character.len_utf8();
            }
        }
    }
    active
}

pub fn command_declaration(
    source: &str,
    start: usize,
    command: &str,
    end: usize,
) -> Option<crate::source_model::Declaration> {
    let (base, variant) = split_name(command)?;
    let shape = definition_shape(base, variant)?;
    let parts = definition_parts(source, command, end)?;
    let name = parts.target?;
    let count = if shape.parameter_text {
        let text = parts.parameter_text?;
        let parameter_text = &source[text.clone()];
        let signature = match syntax::arguments::parameter_signature(parameter_text) {
            Some(signature) => signature,
            None if expl_syntax_active_at(source, start) => {
                let mut normalized = String::with_capacity(text.len());
                let mut comment = false;
                let mut cursor = text.start;
                while cursor < text.end {
                    let byte = source.as_bytes()[cursor];
                    if comment {
                        let character = source[cursor..].chars().next()?;
                        normalized.push(character);
                        cursor += character.len_utf8();
                        comment = character != '\n';
                    } else if byte == b'%' {
                        normalized.push('%');
                        cursor += 1;
                        comment = true;
                    } else if byte == b'\\' {
                        if let Some((_, finish)) = syntax::command_at(source, cursor)
                            && finish <= text.end
                        {
                            normalized.push_str(&source[cursor..finish]);
                            cursor = finish;
                        } else {
                            normalized.push('\\');
                            cursor += 1;
                        }
                    } else {
                        let character = source[cursor..].chars().next()?;
                        if !matches!(character, ' ' | '\t' | '\r' | '\n') {
                            normalized.push(character);
                        }
                        cursor += character.len_utf8();
                    }
                }
                syntax::arguments::parameter_signature(&normalized)?
            }
            None => return None,
        };
        signature
            .bytes()
            .all(|slot| slot == b'm')
            .then_some(signature.len())?
    } else {
        let (_, suffix) = name.rsplit_once(':')?;
        (suffix.len() <= 9 && suffix.bytes().all(|byte| b"nNcCoVvxef".contains(&byte)))
            .then_some(suffix.len())?
    };
    Some(crate::source_model::Declaration {
        name,
        span: start..parts.body.end,
        body: parts.body.start + 1..parts.body.end - 1,
        signature: Some(crate::config::EnvironmentArguments {
            arguments: count,
            signature: Some("m".repeat(count)),
            ..Default::default()
        }),
    })
}

/// Returns contiguous indices for data slots; use `is_code_argument` to determine code-formatting roles.
pub fn stored_slots(base: &str, signature: &str) -> Option<Range<usize>> {
    let single = match base {
        "tl_set" | "tl_gset" => &[
            "Nn", "No", "NV", "Nv", "Ne", "Nf", "Nx", "cn", "co", "cV", "cv", "ce", "cf", "cx",
        ][..],
        "tl_const" => &["Nn", "NV", "Ne", "cn", "cV", "ce", "Nx", "cx"][..],
        "tl_put_left" | "tl_put_right" | "tl_gput_left" | "tl_gput_right" | "seq_put_left"
        | "seq_put_right" | "seq_gput_left" | "seq_gput_right" | "clist_set" | "clist_gset"
        | "clist_put_left" | "clist_put_right" | "clist_gput_left" | "clist_gput_right" => &[
            "Nn", "NV", "Nv", "Ne", "No", "Nx", "cn", "cV", "cv", "ce", "co", "cx",
        ][..],
        "clist_const" => &["Nn", "Ne", "Nx", "cn", "ce", "cx"][..],
        "str_set" | "str_gset" | "str_const" | "str_put_left" | "str_put_right"
        | "str_gput_left" | "str_gput_right" => {
            &["Nn", "NV", "Ne", "Nx", "cn", "cV", "ce", "cx"][..]
        }
        "regex_set" | "regex_gset" | "regex_const" => &["Nn"][..],
        _ => &[],
    };
    if has_signature(base, signature, single) {
        return Some(1..2);
    }
    let slots = match base {
        "tl_replace_once" | "tl_replace_all" | "tl_greplace_once" | "tl_greplace_all" => {
            let variants = [
                "Nnn", "NnV", "Nne", "NVn", "Nen", "Nee", "cnn", "cnV", "cne", "cVn", "cen", "cee",
                "Nxn", "Nnx", "Nxx", "cxn", "cnx", "cxx",
            ];
            has_signature(base, signature, &variants).then_some(1..3)?
        }
        "seq_set_split" | "seq_gset_split" => {
            let variants = ["Nnn", "NVn", "NnV", "NVV", "Nne", "Nee", "Nnx", "Nxx"];
            has_signature(base, signature, &variants).then_some(1..3)?
        }
        "seq_set_split_keep_spaces" | "seq_gset_split_keep_spaces" => {
            let variants = ["Nnn", "NnV"];
            has_signature(base, signature, &variants).then_some(1..3)?
        }
        "seq_set_from_clist" | "seq_gset_from_clist" => {
            let variants = ["NN", "Nc", "cN", "cc", "Nn", "cn"];
            has_signature(base, signature, &variants).then_some(1..2)?
        }
        "clist_set_from_seq" | "clist_gset_from_seq" => {
            let variants = ["NN", "Nc", "cN", "cc"];
            has_signature(base, signature, &variants).then_some(1..2)?
        }
        "prop_set_from_keyval"
        | "prop_gset_from_keyval"
        | "prop_const_from_keyval"
        | "prop_put_from_keyval"
        | "prop_gput_from_keyval" => {
            let variants = ["Nn", "cn"];
            has_signature(base, signature, &variants).then_some(1..2)?
        }
        "prop_put" | "prop_gput" => {
            let variants = [
                "Nnn", "NnV", "Nnv", "Nne", "NVn", "NVV", "NVv", "NVe", "Nvn", "NvV", "Nvv", "Nve",
                "Nen", "NeV", "Nev", "Nee", "Nno", "Non", "Noo", "Nnx", "NVx", "NxV", "Nxx", "cnn",
                "cnV", "cnv", "cne", "cVn", "cVV", "cVv", "cVe", "cvn", "cvV", "cvv", "cve", "cen",
                "ceV", "cev", "cee", "cno", "con", "coo", "cnx", "cVx", "cxV", "cxx",
            ];
            has_signature(base, signature, &variants).then_some(1..3)?
        }
        "prop_put_if_not_in" | "prop_gput_if_not_in" => {
            let variants = [
                "Nnn", "NnV", "Nnv", "Nne", "NVn", "NVV", "NVv", "NVe", "Nvn", "NvV", "Nvv", "Nve",
                "Nen", "NeV", "Nev", "Nee", "cnn", "cnV", "cnv", "cne", "cVn", "cVV", "cVv", "cVe",
                "cvn", "cvV", "cvv", "cve", "cen", "ceV", "cev", "cee",
            ];
            has_signature(base, signature, &variants).then_some(1..3)?
        }
        "prop_put_if_new" | "prop_gput_if_new" => {
            let variants = ["Nnn", "NnV", "NVn", "cnn", "cnV", "cVn"];
            has_signature(base, signature, &variants).then_some(1..3)?
        }
        _ => return None,
    };
    Some(slots)
}

pub fn stored_arguments(source: &str, name: &str, end: usize) -> Option<Range<usize>> {
    let (base, signature) = split_name(name)?;
    let slots = stored_slots(base, signature)?;
    let call = crate::code_layout::expl3::parse_call(source, name, end)?;
    Some(call.arguments.get(slots.start)?.range.start..call.arguments.get(slots.end - 1)?.range.end)
}

/// Static variant/conditional generators and conditional aliases read arguments only, without a replacement body.
pub fn generation_data_end(source: &str, name: &str, end: usize) -> Option<usize> {
    let (base, signature) = split_name(name)?;
    let shape = match (base, signature) {
        ("cs_generate_variant", "Nn" | "cn") => "mm",
        ("prg_generate_conditional_variant", "Nnn")
        | (
            "prg_new_eq_conditional" | "prg_set_eq_conditional" | "prg_gset_eq_conditional",
            "NNn",
        ) => "mmm",
        _ => return None,
    };
    let args = crate::layout::signature_argument_ranges(source, end..source.len(), shape.bytes());
    (args.len() == shape.len()).then(|| args.last().expect("nonempty signature").end)
}

pub fn case_test_data(source: &str, name: &str, end: usize) -> Option<Vec<Range<usize>>> {
    let (base, signature) = split_name(name)?;
    let (list_slot, test_slot, case_shape) = match base {
        "str_case" | "str_case_e" | "tl_case" | "int_case" | "dim_case"
            if has_signature(
                base,
                signature,
                &[
                    "nn", "nnT", "nnF", "nnTF", "Nn", "NnT", "NnF", "NnTF", "Vn", "VnT", "VnF",
                    "VnTF", "en", "enT", "enF", "enTF", "nV", "nVT", "nVF", "nVTF", "ne", "neT",
                    "neF", "neTF", "nv", "nvT", "nvF", "nvTF",
                ],
            ) =>
        {
            (1, Some(0), CaseListShape::KeysOnly)
        }
        "tl_case" if matches!(signature, "cn" | "cnT" | "cnF" | "cnTF") => {
            (1, Some(0), CaseListShape::KeysOnly)
        }
        "regex_match_case" if matches!(signature, "nn" | "nnT" | "nnF" | "nnTF") => {
            (0, Some(1), CaseListShape::KeysOnly)
        }
        "regex_replace_case_once" | "regex_replace_case_all"
            if matches!(signature, "nN" | "nNT" | "nNF" | "nNTF") =>
        {
            (0, None, CaseListShape::AllItems)
        }
        _ => return None,
    };
    let call = crate::code_layout::expl3::parse_call(source, name, end)?;
    if call.arguments.len() != signature.len() {
        return None;
    }
    let list = call.arguments.get(list_slot)?.range.clone();
    if source.as_bytes().get(list.start) != Some(&b'{') || list.end <= list.start + 1 {
        return None;
    }
    let mut ranges = Vec::new();
    if let Some(test_slot) = test_slot {
        ranges.push(call.arguments.get(test_slot)?.range.clone());
    }
    let mut cursor = list.start + 1;
    while cursor < list.end - 1 {
        let key_start = trivia::skip(source, cursor);
        if key_start >= list.end - 1 {
            break;
        }
        let key_end = syntax::balanced_end(source, key_start, b'{', b'}')?;
        let value_start = trivia::skip(source, key_end);
        let value_end = syntax::balanced_end(source, value_start, b'{', b'}')?;
        if value_end > list.end - 1 {
            return None;
        }
        ranges.push(key_start..key_end);
        if case_shape == CaseListShape::AllItems {
            ranges.push(value_start..value_end);
        }
        cursor = value_end;
    }
    (cursor == list.end - 1 || trivia::skip(source, cursor) == list.end - 1).then_some(ranges)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CaseListShape {
    KeysOnly,
    AllItems,
}
