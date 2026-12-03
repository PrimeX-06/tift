//! Positional grammar for common mathematical packages.
//! Shapes are shared by structural ownership and math-domain inference.

#[derive(Clone, Copy)]
pub(crate) struct Signature {
    pub shape: &'static str,
    // M = math; T = text; I = inherited text/math; U = literal data.
    pub domains: &'static str,
}

pub(crate) fn tabstack_matrix(name: &str) -> bool {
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

pub(crate) fn substack_breaks(
    source: &str,
    command: &crate::syntax::Token,
    following: &[crate::syntax::Token],
    config: &crate::CompiledConfig,
) -> Option<Vec<usize>> {
    use crate::syntax::TokenKind;
    let start = crate::trivia::skip(source, command.span.end);
    let end = crate::syntax::balanced_end(source, start, b'{', b'}')?;
    let call = &source[command.span.start..end];
    if !call.contains(r"\\")
        || (!call.contains('\n')
            && crate::wrap::display_width(call, 0, config.config.indent.width)
                <= config.config.wrap.columns)
    {
        return None;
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
    Some(breaks)
}

pub(crate) fn command(name: &str) -> Option<Signature> {
    let (shape, domains) = match name.trim_end_matches('*') {
        // mathtools: style selector followed by math; bracket dimensions stay data.
        "mathclap" | "mathllap" | "mathrlap" | "cramped" | "crampedllap" | "crampedrlap"
        | "crampedclap" => ("om", "UM"),
        "underbracket" | "overbracket" => ("oom", "UUM"),
        "splitfrac" | "splitdfrac" | "accentset" | "underaccent" => ("mm", "MM"),
        "prescript" => ("mmm", "MMM"),
        "crampedsubstack" | "undertilde" => ("m", "M"),
        "mathlarger" | "mathsmaller" => ("m", "M"),
        // amsmath's stacked annotations and named operators contain ordinary
        // math/text atoms whose inner formatting should remain available.
        "substack" => ("m", "M"),
        "operatorname" => ("m", "T"),
        // Common alphabet wrappers supplied by amsfonts, bbm, dsfont,
        // mathrsfs, bbold, mathbbol and bm.
        "mathbb" | "mathfrak" | "mathcal" | "mathscr" | "mathbbm" | "mathds" | "bm" => ("m", "M"),
        // centernot measures and overlays one complete relation operand.
        "centernot" => ("m", "M"),
        "stackrel" | "stackbin" => ("omm", "MMM"),
        // esvect vectors are a single math operand; the starred spelling
        // adds a second operand for an attached subscript.
        "vv" if name.ends_with('*') => ("mm", "MM"),
        "vv" => ("m", "M"),
        // scalerel wrappers use metadata constraints before math operands.
        "scalerel" | "stretchrel" => ("s o o m m", "UUUMM"),
        "scaleto" | "stretchto" => ("omm", "UMM"),
        "scaleleftright" | "stretchleftright" => ("ommm", "UMMM"),
        "hstretch" | "vstretch" | "scaleobj" => ("mm", "UM"),
        // leftidx takes literal index tokens around a math object.
        "leftidx" => ("mmm", "UMU"),
        "ltrans" => ("m", "M"),
        // faktor optionally applies a math style to both quotient operands.
        "factor" => ("omm", "UMM"),
        // stackengine's primitive and compact two-item stacking commands.
        "stackengine" => ("mmmmmmmm", "UMMUUUUU"),
        "stackon" | "stackunder" | "stackanchor" => ("omm", "UII"),
        "Shortstack" | "Longstack" | "Shortunderstack" | "Longunderstack" | "Centerstack"
        | "Vectorstack" => ("om", "UI"),
        // tabstackengine stacks tab-delimited rows or vectors.
        "tabbedstackon" | "alignstackon" | "tabbedstackunder" | "alignstackunder"
        | "tabbedstackanchor" | "alignstackanchor" => ("omm", "UII"),
        "tabularstackon" | "tabularstackunder" | "tabularstackanchor" => ("ommm", "UIII"),
        // isomath and common alphabet packages use ordinary single math slots.
        "mathbfit" | "mathsfit" | "mathsfbfit" | "vectorsym" | "matrixsym" | "tensorsym" => {
            ("m", "M")
        }
        // amsmath: optional smash alignment selector, then a math body.
        "smash" => ("om", "IM"),
        // mathtools provides these semantic aliases with ordinary math bodies.
        "mathmakebox" => ("oom", "UUM"),
        "cancel" | "bcancel" | "xcancel" => ("m", "I"),
        "cancelto" => ("mm", "MM"),
        "nicefrac" => ("omm", "UII"),
        "sfrac" => ("omom", "UIUI"),
        // Extensible arrows have mathematical upper/lower labels.
        "xleftrightarrow"
        | "xLeftarrow"
        | "xRightarrow"
        | "xLeftrightarrow"
        | "xhookleftarrow"
        | "xhookrightarrow"
        | "xmapsto"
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
        // commath 0.3: optional derivative order, function, variable.
        "od" | "tod" | "dod" | "pd" | "tpd" | "dpd" => ("omm", "MMM"),
        "md" | "tmd" | "dmd" => ("mmmmmm", "MMMMMM"),
        // tensor 2.2: optional left indices, object, right indices.
        "tensor" => ("omm", "MMM"),
        "indices" => ("m", "M"),
        "nuclide" => ("oom", "MMM"),
        // braket: one mathematical argument, including vertical-bar separators.
        "bra" | "ket" | "braket" | "Bra" | "Ket" | "Braket" | "set" | "Set" => ("m", "M"),
        // Declaration bodies must retain their literal token spelling.
        "DeclarePairedDelimiter" => ("mmm", "UUU"),
        "DeclarePairedDelimiterX" => ("mommm", "UUUUU"),
        "DeclarePairedDelimiterXPP" => ("mommmmm", "UUUUUUU"),
        "reDeclarePairedDelimiterInnerWrapper" => ("mmm", "UUU"),
        _ => return super::scientific::math_signature(name),
    };
    Some(Signature { shape, domains })
}

pub(crate) const ALIGNMENT_ENVIRONMENTS: &[&str] = &[
    "dcases", "dcases*", "rcases", "rcases*", "drcases", "drcases*", "cases*", "darray", "mmatrix",
];

pub(crate) fn header_signature(name: &str) -> Option<&'static str> {
    Some(match name {
        // nccmath's compact equation wrappers accept a single optional size.
        "fleqn" | "ceqn" => "",
        "medsize" | "mmatrix" => "",
        "dmath" | "dmath*" | "dseries" | "dseries*" | "dgroup" | "dgroup*" | "darray" => "o",
        "dcases" | "dcases*" | "rcases" | "rcases*" | "drcases" | "drcases*" | "cases*" => "",
        _ => return super::scientific::header_signature(name),
    })
}

pub(crate) fn is_math_environment(name: &str) -> bool {
    ALIGNMENT_ENVIRONMENTS.contains(&name)
        || super::scientific::is_math_environment(name)
        || matches!(name, "dmath" | "dmath*" | "medsize")
}

pub(crate) fn text_case_column(name: &str) -> bool {
    matches!(name, "dcases*" | "rcases*" | "drcases*" | "cases*")
}

pub(crate) fn has_extensions(source: &str) -> bool {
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
