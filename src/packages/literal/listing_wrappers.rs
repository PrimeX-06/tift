//! Packages that collect their source through tcolorbox or listings.

use super::InvocationContext;

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub fn tkz_manual_main(path: &Path) -> Option<PathBuf> {
    if path.extension()? != "tex" {
        return None;
    }
    let stem = path.file_stem()?.to_str()?;
    let prefix = ["TKZdoc-elements-", "TKZdoc-euclide-"]
        .into_iter()
        .find(|prefix| stem.starts_with(prefix))?;
    Some(path.with_file_name(format!("{prefix}main.tex")))
}

// easyfloats installs its Markdown reader after the preamble. Only chapter
// inputs executed after that hook inherit the backtick delimiter.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub fn easyfloats_chapter_backtick(path: &Path) -> Option<char> {
    fn code(line: &str) -> &str {
        line.split('%').next().unwrap_or_default().trim()
    }
    let content = path.parent()?;
    if content.file_name()? != "content" || path.extension()? != "tex" {
        return None;
    }
    let root = content.parent()?;
    let main = std::fs::read_to_string(root.join("easyfloats.tex")).ok()?;
    let mut body = main.lines().map(code);
    let mut pre = body
        .by_ref()
        .take_while(|line| *line != r"\begin{document}");
    if !pre.any(|s| s == r"\input{preamble/markdown}")
        || !pre.any(|s| s == r"\newcommand{\myinput}[1]{\input{#1}\unskip}")
    {
        return None;
    }
    pre.for_each(drop);
    let chapter = format!(r"\myinput{{content/{}}}", path.file_stem()?.to_str()?);
    if !body
        .take_while(|s| *s != r"\end{document}")
        .any(|s| s.starts_with(&chapter))
    {
        return None;
    }
    let markdown = std::fs::read_to_string(root.join("preamble/markdown.tex")).ok()?;
    let mut lines = markdown.lines().map(code);
    if !lines.any(|s| s == r"\long\def\@MarkdownVerb@do#1`{")
        || !lines.any(|s| s == r"\AfterEndPreamble{")
    {
        return None;
    }
    (lines.any(|s| s == r"\catcode``=\active")
        && lines.any(|s| s == r"\def`{")
        && lines.any(|s| s == r"{\MarkdownVerb}"))
    .then_some('`')
}

// Both TKZ manuals use literal chapter inputs and install shortvrb in
// a begin-document hook. The class alone does not activate the delimiter.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub fn tkz_short_verb_chapters(source: &str) -> HashSet<String> {
    let mut chapters = HashSet::new();
    let mut active = false;
    let mut document = false;
    for line in source.lines() {
        let line = line.split('%').next().unwrap_or_default().trim();
        match line {
            r"\AtBeginDocument{\MakeShortVerb{\|}}" if !document => active = true,
            r"\begin{document}" => document = true,
            r"\end{document}" => break,
            r"\DeleteShortVerb{\|}" if document => active = false,
            r"\MakeShortVerb{\|}" if document => active = true,
            _ if document && active => {
                if let Some(child) = line
                    .strip_prefix(r"\input{")
                    .and_then(|s| s.strip_suffix('}'))
                {
                    chapters.insert(child.strip_suffix(".tex").unwrap_or(child).to_owned());
                }
            }
            _ => {}
        }
    }
    chapters
}

// The class prints the source of these arguments, sometimes before executing it.
pub fn tutodoc_printed_files<'a>(
    source: &'a str,
    model: &crate::source_model::SourceModel,
) -> Vec<&'a str> {
    model
        .tokens()
        .iter()
        .filter_map(|token| {
            let (name, end) = token.control(source)?;
            let signature = match name {
                "tdoclatexshow" => "om",
                "tdoclatexinput" => "odm",
                "tdoccodeinput" => "odmm",
                _ => return None,
            };
            if !model
                .invocation_context_at(token.span.start)
                .has_package("tutodoc")
            {
                return None;
            }
            let args = crate::layout::signature_argument_ranges(
                source,
                end..source.len(),
                signature.bytes(),
            );
            source[args.last()?.clone()]
                .strip_prefix('{')?
                .strip_suffix('}')
                .map(str::trim)
        })
        .collect()
}

pub fn matches_printed_file(pattern: &str, filename: &str) -> bool {
    let matches = |candidate: &str| {
        let Some((prefix, rest)) = pattern.split_once('\\') else {
            return pattern == candidate;
        };
        // A single control word may supply part of a basename in a loop.
        let suffix = rest.trim_start_matches(|c: char| c.is_ascii_alphabetic());
        !prefix.is_empty()
            && suffix.len() < rest.len()
            && candidate
                .strip_prefix(prefix)
                .and_then(|tail| tail.strip_suffix(suffix))
                .is_some_and(|value| !value.is_empty() && !value.contains('/'))
    };
    matches(filename) || filename.strip_suffix(".tex").is_some_and(matches)
}

pub const VERBATIM_ENVIRONMENTS: &[&str] = &[
    "codeview",
    "codeview*",
    "termcode",
    "highlightblock",
    "hllblock",
    "tkzexample",
    "tkzltxexample",
    "lstsample",
    "ctikzExample",
];

pub fn header_signature(name: &str) -> Option<&'static str> {
    match name {
        // codebox.sty:346,376 and terminalcode.sty:222.
        "codeview" | "codeview*" | "termcode" => Some("om"),
        // highlightlatex.sty:188,199.
        "highlightblock" | "hllblock"
        // tkzexample.sty collects the example source through its literal end marker.
        | "tkzexample" | "tkzltxexample"
        | "ctikzExample" => Some("o"),
        // lstdoc.sty writes this listings body to a file and inputs it again.
        "lstsample" => Some("omm"),
        _ => None,
    }
}

pub fn is_terminal_listing(name: &str) -> bool {
    matches!(
        name,
        "TermUnix" | "TermWin" | "TermMac" | "TerminalUnix" | "TerminalWin" | "TerminalMac"
    )
}

pub fn context_header_signature(
    name: &str,
    context: &InvocationContext<'_>,
) -> Option<&'static str> {
    match name {
        // cje.cls uses a delimited macro with other-character backslashes.
        "smallverbatim" if context.has_package("cje") => Some(""),
        // pdfwidgets.sty writes the source with moreverb's verbatimwrite.
        "vquote" if context.has_package("pdfwidgets") => Some(""),
        // ctex-faq.sty uses verbatim@start to collect the example file.
        "example" | "code" | "prompt" if context.has_package("ctex-faq") => Some(""),
        // figput.sty collects JavaScript with xsim or discards it as a comment.
        "figput" if context.has_package("figput") => Some("m"),
        "tdoccode" if context.has_package("tutodoc") => Some("odm"),
        "tdoclatex" if context.has_package("tutodoc") => Some("od"),
        // neoschool.cls defines code with NewTCBListing for both backends.
        "code" | "code*" | "codenonum" if context.has_package("neoschool") => Some("om"),
        // forest-doc.sty displays these lines through listings and saves a copy.
        "forestexample" if context.has_package("forest-doc") => Some("o"),
        "PDExample" | "PDListing" if context.has_package("packdoc") => Some(""),
        "numVblock" if context.has_package("numberedblock") => Some("o"),
        "codeexample"
            if context.has_package("pgfmanual-en-macros") || context.has_package("compsci") =>
        {
            Some("o")
        }
        "codeexample*" if context.has_package("compsci") => Some(""),
        "latexcode" | "bashcode" | "pythoncode" | "htmlcode"
            if context.has_package("webquiz-doc") =>
        {
            Some("")
        }
        // codelisting.sty defines this stored source reader with \newenvsc.
        "codestore" if context.has_package("codelisting") => Some("o"),
        "vdm_al" | "vdmsl" | "vdmsl_10" | "vdmpp" | "vdmpp_10" | "vdmrt" | "vdmrt_10"
            if context.has_package("vdmlisting") =>
        {
            Some("o")
        }
        "vdmrealtimeinfo" if context.has_package("vdmlisting") => Some(""),
        _ if is_terminal_listing(name) && context.has_package("sim-os-menus") => Some("om"),
        // naive-ebnf tokenizes punctuation in the collected grammar body.
        "ebnf" if context.has_package("naive-ebnf") => Some("o"),
        "example" | "sidebyside" | "sourcecode" | "bash"
            if context.has_package("cnltx-example") =>
        {
            Some("o")
        }
        "externalDocument" if context.has_package("hvextern") => Some("om"),
        "exdispExample" if context.has_package("tcolorbox.doc.s_main") => Some("om"),
        "exdispExample*" if context.has_package("tcolorbox.doc.s_main") => Some("mm"),
        "ltxexample" | "ltxcode" if context.has_package("ltxdockit") => Some("o"),
        // showexpl.sty defines this with \lstnewenvironment and prints its source.
        "LTXexample" if context.has_package("showexpl") => Some("o"),
        // clrscode3e.sty:223 also defines codebox, as ordinary TeX.
        "codebox" | "codebox*" if context.has_package("codebox") => Some("om"),
        // The second listings parameter consumes a line-end token in the
        // normal block form, so it is not a source header argument.
        "python" if context.has_package("pythonhighlight") => Some("o"),
        "python" if context.has_package("python") => Some("o"),
        // minted-code.sty:38--98 supplies these generic names via newtcblisting.
        "codeblock" | "codeblockA" if context.has_package("minted-code") => Some("o"),
        "exampleA" | "exampleB" | "exampleC" | "exampleM" if context.has_package("minted-code") => {
            Some("om")
        }
        _ => None,
    }
}

pub fn inline_end(
    source: &str,
    name: &str,
    cursor: usize,
    context: &InvocationContext<'_>,
) -> Option<usize> {
    let mut cursor = crate::trivia::skip(source, cursor);
    if name == "tdoccodein" && context.has_package("tutodoc") {
        cursor =
            crate::layout::signature_argument_ranges(source, cursor..source.len(), "om".bytes())
                .last()?
                .end;
        return crate::packages::code::inline_code_end(source, "Verb", cursor);
    }
    if name == "PDInline" && context.has_package("packdoc")
        || name == "tdoclatexin" && context.has_package("tutodoc")
    {
        return crate::packages::code::generated_inline_end(
            source,
            crate::packages::code::GeneratedInlineKind::Minted,
            cursor,
        );
    }
    if name == "inlinecode" && context.has_package("pdfToolbox") {
        let delimiter = source.get(cursor..)?.chars().next()?;
        cursor += delimiter.len_utf8();
        return source[cursor..]
            .find(delimiter)
            .map(|offset| cursor + offset + delimiter.len_utf8());
    }
    if name == "KKverb" && (context.has_package("kkluaverb") || context.has_package("KKluaverb")) {
        if source.as_bytes().get(cursor) != Some(&b'|') {
            return None;
        }
        cursor += 1;
        return source[cursor..].find('|').map(|offset| cursor + offset + 1);
    }
    match name {
        // highlightlatex.sty:209 forwards options; pythonhighlight.sty:158
        // already supplies a fixed style option to listings.
        "hll" if context.has_package("highlightlatex") => {
            if source.as_bytes().get(cursor) == Some(&b'[') {
                cursor = crate::trivia::skip(
                    source,
                    crate::syntax::balanced_end(source, cursor, b'[', b']')?,
                );
            }
        }
        "pyth" if context.has_package("pythonhighlight") => {}
        "LatexCode" | "BashCode" | "PythonCode" | "HTMLCode"
            if context.has_package("webquiz-doc") => {}
        _ => return None,
    }
    let delimiter = source.get(cursor..)?.chars().next()?;
    let close = if delimiter == '{' { '}' } else { delimiter };
    let body = cursor + delimiter.len_utf8();
    let line = source[body..].split(['\r', '\n']).next()?;
    line.find(close)
        .map(|offset| body + offset + close.len_utf8())
}
