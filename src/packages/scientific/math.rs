//! Positional grammar for common mathematical packages.
//! Shapes are shared by structural ownership and math-domain inference.

#[derive(Clone, Copy)]
pub struct Signature {
    pub shape: &'static str,
    // M = math; T = text; I = inherited text/math; U = literal data.
    pub domains: &'static str,
}

pub fn tabstack_matrix(name: &str) -> bool {
    matches!(
        name,
        "Matrixstack"
            | "tabbedVectorstack"
            | "parenMatrixstack"
            | "braceMatrixstack"
            | "bracketMatrixstack"
            | "vertMatrixstack"
    )
}

pub fn alignat_environment(name: &str) -> bool {
    matches!(
        name,
        "alignat" | "alignat*" | "xalignat" | "xalignat*" | "xxalignat"
    )
}

pub fn display_environment(name: &str) -> bool {
    alignat_environment(name)
        || matches!(
            name.trim_end_matches('*'),
            "equation" | "displaymath" | "align" | "eqnarray" | "gather" | "multline" | "flalign"
        )
}

pub fn core_environment(name: &str) -> bool {
    display_environment(name)
        || crate::config::matrix_environment(name)
        || matches!(
            name.trim_end_matches('*'),
            "math"
                | "aligned"
                | "alignedat"
                | "gathered"
                | "split"
                | "array"
                | "subarray"
                | "cases"
                | "multlined"
        )
}

pub fn is_sized_delimiter(name: &str) -> bool {
    matches!(
        name,
        "left"
            | "right"
            | "middle"
            | "big"
            | "Big"
            | "bigg"
            | "Bigg"
            | "bigm"
            | "Bigm"
            | "biggm"
            | "Biggm"
            | "bigl"
            | "bigr"
            | "Bigl"
            | "Bigr"
            | "biggl"
            | "biggr"
            | "Biggl"
            | "Biggr"
    )
}

pub fn is_display_block(block: &crate::syntax::SharedBlock) -> bool {
    use crate::syntax::BlockKind;
    !block.end.is_empty()
        && (block.kind == BlockKind::Special
            && matches!(block.name.as_str(), "displayMath" | "displayMathTeX")
            || block.kind == BlockKind::Environment && display_environment(&block.name))
}

pub fn substack_breaks(
    source: &str,
    command: &crate::syntax::LayoutToken,
    following: &[crate::syntax::LayoutToken],
    config: &crate::CompiledConfig,
) -> Option<Vec<usize>> {
    use crate::syntax::TokenKind;
    let start = crate::trivia::skip(source, command.span.end);
    let end = crate::syntax::balanced_end(source, start, b'{', b'}')?;
    let call = &source[command.span.start..end];
    if !call.contains(r"\\") || source[command.span.end..start].contains('%') {
        return None;
    }
    let full_stack = &source[command.span.clone()] == r"\substack" && !call.contains('\n');
    if !call.contains('\n') {
        let measured = if full_stack {
            let line = crate::syntax::line_start(source, command.span.start)
                ..crate::syntax::line_end(source, end);
            source[line].trim_end_matches(['\r', '\n'])
        } else {
            call
        };
        if crate::wrap::display_width(measured, 0, config.config.indent.width)
            <= config.config.math_columns()
        {
            return None;
        }
    }
    let mut breaks = Vec::new();
    let mut depth = 0usize;
    let mut row_start = start + 1;
    for token in following
        .iter()
        .take_while(|token| token.span.start < end - 1)
    {
        if token.span.start <= start {
            continue;
        }
        match token.kind {
            TokenKind::Comment
            | TokenKind::Protected
            | TokenKind::BeginEnvironment
            | TokenKind::EndEnvironment => return None,
            TokenKind::OpenBrace => depth += 1,
            TokenKind::CloseBrace => depth = depth.checked_sub(1)?,
            TokenKind::Command if depth == 0 && &source[token.span.clone()] == r"\\" => {
                if source[row_start..token.span.start].trim().is_empty()
                    || source[token.span.end..end - 1]
                        .trim_start()
                        .starts_with(['*', '['])
                {
                    return None;
                }
                row_start = token.span.end;
                breaks.push(row_start);
            }
            _ => (),
        }
    }
    if breaks.is_empty() || source[row_start..end - 1].trim().is_empty() {
        return None;
    }
    if full_stack {
        breaks.insert(0, start + 1);
        breaks.push(end - 1);
    }
    Some(breaks)
}

pub fn command(name: &str) -> Option<Signature> {
    let (shape, domains) = match name.trim_end_matches('*') {
        // mathtools: style selector followed by math; bracket dimensions stay data.
        "mathclap" | "mathllap" | "mathrlap" | "cramped" | "crampedllap" | "crampedrlap"
        | "crampedclap" => ("om", "UM"),
        "underbracket" | "overbracket"
        // mathtools provides these semantic aliases with ordinary math bodies.
        | "mathmakebox" => ("oom", "UUM"),
        "splitfrac" | "splitdfrac" | "accentset" | "underaccent"
        | "cancelto" => ("mm", "MM"),
        "prescript" => ("mmm", "MMM"),
        "operatorname" => ("m", "T"),
        "stackrel" | "stackbin"
        // commath 0.3: optional derivative order, function, variable.
        | "od" | "tod" | "dod" | "pd" | "tpd" | "dpd"
        // tensor 2.2: optional left indices, object, right indices.
        | "tensor" => ("omm", "MMM"),
        // esvect vectors are a single math operand; the starred spelling
        // adds a second operand for an attached subscript.
        "vv" if name.ends_with('*') => ("mm", "MM"),
        "crampedsubstack" | "undertilde"
        | "mathlarger" | "mathsmaller"
        // amsmath's stacked annotations and named operators contain ordinary
        // math/text atoms whose inner formatting should remain available.
        | "substack"
        // Common alphabet wrappers supplied by amsfonts, bbm, dsfont,
        // mathrsfs, bbold, mathbbol and bm.
        | "mathbb" | "mathfrak" | "mathcal" | "mathscr" | "mathbbm" | "mathds" | "bm"
        // centernot measures and overlays one complete relation operand.
        | "centernot"
        | "vv"
        | "ltrans"
        // isomath and common alphabet packages use ordinary single math slots.
        | "mathbfit" | "mathsfit" | "mathsfbfit" | "vectorsym" | "matrixsym" | "tensorsym"
        | "indices"
        // braket: one mathematical argument, including vertical-bar separators.
        | "bra" | "ket" | "braket" | "Bra" | "Ket" | "Braket" | "set" | "Set" => ("m", "M"),
        // scalerel wrappers use metadata constraints before math operands.
        "scalerel" | "stretchrel" => ("s o o m m", "UUUMM"),
        "scaleto" | "stretchto"
        // faktor optionally applies a math style to both quotient operands.
        | "factor" => ("omm", "UMM"),
        "scaleleftright" | "stretchleftright" => ("ommm", "UMMM"),
        "hstretch" | "vstretch" | "scaleobj" => ("mm", "UM"),
        // leftidx takes literal index tokens around a math object.
        "leftidx" => ("mmm", "UMU"),
        // stackengine's primitive and compact two-item stacking commands.
        "stackengine" => ("mmmmmmmm", "UMMUUUUU"),
        "stackon" | "stackunder" | "stackanchor"
        // tabstackengine stacks tab-delimited rows or vectors.
        | "tabbedstackon" | "alignstackon" | "tabbedstackunder" | "alignstackunder"
        | "tabbedstackanchor" | "alignstackanchor"
        | "nicefrac" => ("omm", "UII"),
        "Shortstack" | "Longstack" | "Shortunderstack" | "Longunderstack" | "Centerstack"
        | "Vectorstack" => ("om", "UI"),
        "tabularstackon" | "tabularstackunder" | "tabularstackanchor" => ("ommm", "UIII"),
        // amsmath: optional smash alignment selector, then a math body.
        "smash" => ("om", "IM"),
        "cancel" | "bcancel" | "xcancel" => ("m", "I"),
        "sfrac" => ("omom", "UIUI"),
        // Extensible arrows have mathematical upper/lower labels.
        "xleftrightarrow"
        | "xLeftarrow"
        | "xRightarrow"
        | "xLeftrightarrow"
        | "xhookleftarrow"
        | "xhookrightarrow"
        | "xmapsto"
        | "xLongrightarrow"
        | "xLongleftarrow"
        | "xlongrightarrow"
        | "xlongleftarrow"
        | "xlongleftrightarrow"
        | "xrightarrow"
        | "xleftarrow"
        | "xleftharpoonup"
        | "xleftharpoondown"
        | "xrightharpoonup"
        | "xrightharpoondown"
        | "xrightleftharpoons"
        | "xleftrightharpoons" => ("om", "MM"),
        "md" | "tmd" | "dmd" => ("mmmmmm", "MMMMMM"),
        "nuclide" => ("oom", "MMM"),
        // Declaration bodies must retain their literal token spelling.
        "DeclarePairedDelimiter"
        | "reDeclarePairedDelimiterInnerWrapper" => ("mmm", "UUU"),
        "DeclarePairedDelimiterX" => ("mommm", "UUUUU"),
        "DeclarePairedDelimiterXPP" => ("mommmmm", "UUUUUUU"),
        _ => return super::scientific::math_signature(name),
    };
    Some(Signature { shape, domains })
}

pub const ALIGNMENT_ENVIRONMENTS: &[&str] = &[
    "dcases", "dcases*", "rcases", "rcases*", "drcases", "drcases*", "cases*", "darray", "mmatrix",
];

pub fn header_signature(name: &str) -> Option<&'static str> {
    Some(match name {
        "dmath" | "dmath*" | "dseries" | "dseries*" | "dgroup" | "dgroup*" | "darray" => "o",
        // nccmath's compact equation wrappers accept a single optional size.
        "fleqn" | "ceqn" | "medsize" | "mmatrix" | "dcases" | "dcases*" | "rcases" | "rcases*"
        | "drcases" | "drcases*" | "cases*" => "",
        _ => return super::scientific::header_signature(name),
    })
}

pub fn is_math_environment(name: &str) -> bool {
    ALIGNMENT_ENVIRONMENTS.contains(&name)
        || super::scientific::is_math_environment(name)
        || matches!(name, "dmath" | "dmath*" | "medsize")
}

pub fn text_case_column(name: &str) -> bool {
    matches!(name, "dcases*" | "rcases*" | "drcases*" | "cases*")
}

pub fn has_extensions(source: &str) -> bool {
    memchr::memchr_iter(b'\\', source.as_bytes()).any(|start| {
        let Some((name, end)) = crate::syntax::command_at(source, start) else {
            return false;
        };
        command(name).is_some_and(|signature| signature.domains.contains(['M', 'I']))
            || name == "begin"
                && source[end..]
                    .trim_start()
                    .strip_prefix('{')
                    .and_then(|rest| rest.split_once('}'))
                    .is_some_and(|(name, _)| is_math_environment(name))
    })
}
