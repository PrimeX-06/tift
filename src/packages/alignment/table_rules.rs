//! Exact table rule command arguments, separate from following data cells.

use crate::syntax;
use crate::trivia;

/// Return the end of one complete rule. Optional arguments belong only to
/// commands that actually read them; a following `{a}` remains a table cell.
pub fn rule_end(source: &str, start: usize, limit: usize, environment: &str) -> Option<usize> {
    let source = source.get(..limit)?;
    let (name, mut cursor) = syntax::command_at(source, start)?;
    let nice_tabular = matches!(environment, "NiceTabular" | "NiceTabularX" | "NiceTabular*");
    let tabularray = matches!(
        environment,
        "tblr" | "longtblr" | "talltblr" | "booktabs" | "longtabs" | "talltabs" | "+array"
    );
    let signature = match name {
        "nopagebreak" if environment == "longtable" => "o",
        "FL" | "ML" | "LL" if environment == "ctable" => "o",
        "NN" if environment == "ctable" => "",
        "cline"
        // The tabularray booktabs library has no parenthesized trim argument,
        // and provides its own extra-rule and row-space commands.
        | "cmidrule" | "cmidrulemore" if tabularray => "om",
        "SetHline"
        | "SetHlines" if tabularray => "omm",
        "SetRow" | "SetRows" if super::tables::is_tabularray(environment) => "m",
        "hline"
        | "addrowspace" if tabularray => "o",
        "hline" | "morecmidrules" | "endfirsthead" | "endhead" | "endfoot" | "endlastfoot" => "",
        "firsthline" | "lasthline" | "hiderowcolors" | "showrowcolors"
            if super::tables::is_table(environment) => "",
        "Hline" if nice_tabular => "o",
        "RowStyle" if nice_tabular => "om",
        "arrayrulecolor" if super::tables::is_table(environment) => "om",
        // In nicematrix's CodeBefore, rowcolor also takes a mandatory row list.
        "rowcolor" if !nice_tabular && super::tables::is_table(environment) => "omoo",
        "cline" | "hhline" | "Xhline" | "noalign" => "m",
        "toprule" | "midrule" | "bottomrule" | "addlinespace" => "o",
        // arydshln reads [dash/gap] after the rule or its column range.
        "hdashline" | "firsthdashline" | "lasthdashline" => "o",
        "cdashline" => "mo",
        "Xcline" => "mm",
        "cmidrule" => "opm",
        "specialrule" => "mmm",
        _ => return None,
    };
    for slot in signature.bytes() {
        let next = trivia::skip_until(source, cursor, limit);
        let (open, close) = match slot {
            b'o' => (b'[', b']'),
            b'p' => (b'(', b')'),
            b'm' => (b'{', b'}'),
            _ => unreachable!(),
        };
        if source.as_bytes().get(next) != Some(&open) {
            if slot == b'm' {
                return None;
            }
            continue;
        }
        cursor = syntax::balanced_end(source, next, open, close)?;
        if cursor > limit {
            return None;
        }
    }
    (cursor <= limit).then_some(cursor)
}
