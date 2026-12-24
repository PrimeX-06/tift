//! Equation helpers from amsmath, mathtools and aligned-overset.

use super::{CommandSpec, InvocationContext};

pub(super) fn context_specification(
    name: &str,
    context: &InvocationContext<'_>,
) -> Option<CommandSpec> {
    if matches!(name, "shoveleft" | "shoveright") {
        // Only mathtools' multlined accepts a literal shift before the formula.
        return match context.environment()? {
            "multline" | "multline*"
                if context.has_package("amsmath") || context.has_package("mathtools") =>
            {
                Some(CommandSpec::new("m", "M", ""))
            }
            "multlined" if context.has_package("mathtools") => {
                Some(CommandSpec::new("om", "UM", "o"))
            }
            _ => None,
        };
    }
    // aligned-overset consumes an optional alignment token between its two
    // operands. Keep both mathematical arguments owned by this invocation.
    (matches!(name, "overset" | "underset") && context.has_package("aligned-overset"))
        .then_some(CommandSpec::new("m t{&} m", "MUM", ""))
}

specifications! {
    // Delimiters, rule thickness and style precede the two operands.
    "genfrac" => ("mmmmmm", "UUUUMM", "mmmm"),
    "Aboxed" => ("m", "M", ""),
    "intertext" | "shortintertext" => ("m", "T", ""),
    "mathtoolsset" => ("m", "U", "m"),
    "mathmbox" => ("m", "M", ""),
    "mathmakebox" => ("oom", "UUM", "oo"),
    "smashoperator" => ("om", "UM", "o"),
    "ArrowBetweenLines" => ("s o", "UM", "s"),
    "MoveEqLeft" => ("o", "U", "o"),
    // amsmath equation numbering controls. Labels and tag formats are literal
    // metadata, while intertext remains printable text above.
    "tag" => ("m", "U", "m"),
    "eqref" => ("m", "U", "m"),
    "refeq" | "noeqref" => ("m", "U", "m"),
    "numberwithin" => ("somm", "UUUU", "somm"),
    "allowdisplaybreaks" | "displaybreak" => ("o", "U", "o"),
    "raisetag" => ("m", "U", "m"),
    // mathtools tag forms retain all delimiter and format tokens as data.
    "newtagform" | "renewtagform" => ("momm", "UUUU", "momm"),
    "usetagform" => ("m", "U", "m"),
    // nccmath medium-size math wrappers and fraction helpers.
    "medmath" | "medop" | "medint" => ("m", "M", ""),
    "medintcorr" => ("m", "U", "m"),
    "mfrac" | "mbinom" => ("mm", "MM", ""),
}
