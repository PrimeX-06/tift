use super::{
    BlockKind, Boundaries, BreakLayout, BreakMode, EditOrigin, preamble_signature, syntax,
};
use crate::config::PreambleGroups;

pub(super) fn record(layout: &BreakLayout<'_, '_>, plan: &mut Boundaries<'_>) {
    let config = &layout.index.config.config;
    if !config.breaks.enabled || config.breaks.categories.contains_key("command") {
        return;
    }
    let allow_blank = config.whitespace.blank_lines.limit() != Some(0);
    let separator = match config.preamble.groups {
        PreambleGroups::Preserve => return,
        PreambleGroups::Separate if !allow_blank => return,
        PreambleGroups::Separate => BreakMode::BlankLine,
        PreambleGroups::Compact if !allow_blank => BreakMode::Line,
        PreambleGroups::Compact => BreakMode::ResetBlankLine,
    };
    let Some(document) = layout.blocks.iter().find(|block| {
        block.kind == BlockKind::Environment && block.name == "document" && block.parent.is_none()
    }) else {
        return;
    };
    let stop = document.begin.start;
    let source = &layout.source[..stop];
    let declared = layout.index.analysis.declared_commands();
    let nested = crate::code_layout::merged(
        layout
            .blocks
            .iter()
            .filter(|block| block.begin.start < stop && block.kind != BlockKind::Command)
            .map(|block| block.body.clone())
            .collect(),
    );
    let mut previous = None;
    for token in layout.tokens {
        let at = token.span.start;
        if at >= stop {
            break;
        }
        if token.kind != syntax::TokenKind::Command
            || previous.is_some_and(|(_, finish)| at < finish)
            || syntax::is_protected(at, layout.protected)
            || syntax::is_protected(at, &nested)
        {
            continue;
        }
        let Some((name, end)) = syntax::command_at(source, at) else {
            continue;
        };
        let base = name.trim_end_matches('*');
        let Some(group) = family(base) else {
            continue;
        };
        if matches!(group, "beamer-styles" | "themes") && !config.beamer.breaks_for(base)
            || matches!(base, "usetikzlibrary" | "tikzset" | "pgfplotsset") && !config.tikz.enabled
            || declared.contains(base)
            || config.syntax.commands.contains_key(base)
            || config.breaks.rules.contains_key(base)
            || config.breaks.rules.contains_key(name)
            || config.protect.commands.iter().any(|cmd| cmd == base)
        {
            continue;
        }
        let Some(finish) = declaration_end(source, base, end, group) else {
            continue;
        };
        // Only whitespace can connect two records. A comment or an unknown
        // command owns its boundary and ends the run.
        if let Some((prior, last)) = previous
            && whitespace_only(source, last, at)
        {
            if prior != group {
                plan.record(at, separator, true, EditOrigin::Layout);
            } else if let Some(first) = source[last..at].find('\n') {
                if config.preamble.groups == PreambleGroups::Compact {
                    // Keep the first line ending and the next declaration's indentation.
                    let extra = last + first + 1..syntax::line_start(source, at);
                    if !extra.is_empty() && !syntax::overlaps(&(last..at), layout.protected) {
                        plan.edits.replace(extra, "");
                    }
                }
            } else {
                plan.record(at, BreakMode::Line, true, EditOrigin::Layout);
            }
        } else if !source[..at]
            .rsplit('\n')
            .next()
            .unwrap_or("")
            .trim()
            .is_empty()
        {
            continue;
        }
        previous = Some((group, finish));
    }
    if let Some((_, last)) = previous
        && whitespace_only(source, last, stop)
        && !config.breaks.categories.contains_key("environment")
        && !config.breaks.rules.contains_key("document")
        && !config
            .protect
            .environments
            .iter()
            .any(|env| env == "document")
        && !syntax::is_protected(stop, layout.protected)
    {
        plan.record(stop, separator, true, EditOrigin::Layout);
    }
}

fn whitespace_only(source: &str, start: usize, end: usize) -> bool {
    start <= end
        && source[start..end]
            .bytes()
            .all(|byte| byte.is_ascii_whitespace())
}

fn declaration_end(source: &str, name: &str, end: usize, group: &str) -> Option<usize> {
    let mut cursor = crate::trivia::skip(source, end);
    if source[cursor..].starts_with('*') {
        cursor += 1;
    }
    let signature = match name {
        "title" | "subtitle" | "author" | "institute" | "date" | "usetheme" | "usecolortheme"
        | "usefonttheme" | "useinnertheme" | "useoutertheme" => "om",
        "setcounter" | "addtocounter" | "setbeamercolor" | "setbeamerfont" => "mm",
        "setbeamertemplate" => {
            match crate::packages::commands::command_signature(source, name, cursor)? {
                "mo" => "moo",
                shape => shape,
            }
        }
        "newtheorem" | "DeclareMathOperator" => {
            crate::packages::commands::declaration_signature(source, name, cursor)?
        }
        _ => preamble_signature(name)?,
    };
    let mut shape = signature.trim_start_matches('s');
    // A macro name may be a single control sequence without enclosing braces.
    cursor = crate::trivia::skip(source, cursor);
    if source[cursor..].starts_with('\\') && matches!(group, "macros" | "math") {
        cursor = syntax::arguments::simple_mandatory_end(source, cursor, &[])?;
        shape = shape.strip_prefix('m')?;
    }
    syntax::arguments::braced_reader_end(source, cursor, shape)
}

fn family(name: &str) -> Option<&'static str> {
    Some(match name {
        "documentclass" => "class",
        "usepackage" | "RequirePackage" | "PassOptionsToPackage" => "packages",
        "newcommand"
        | "renewcommand"
        | "providecommand"
        | "DeclareRobustCommand"
        | "NewDocumentCommand"
        | "RenewDocumentCommand"
        | "ProvideDocumentCommand"
        | "DeclareDocumentCommand" => "macros",
        "DeclareMathOperator" | "DeclarePairedDelimiter" => "math",
        "newenvironment"
        | "renewenvironment"
        | "NewDocumentEnvironment"
        | "RenewDocumentEnvironment"
        | "ProvideDocumentEnvironment"
        | "DeclareDocumentEnvironment" => "environments",
        "theoremstyle" | "newtheorem" | "newtheoremstyle" => "theorems",
        "title" | "subtitle" | "author" | "institute" | "date" => "metadata",
        "geometry" | "pagestyle" | "newlength" | "setlength" | "addtolength" => "layout",
        "newcounter" | "setcounter" | "addtocounter" => "counters",
        "setbeamercolor" | "setbeamerfont" | "setbeamertemplate" => "beamer-styles",
        "usetheme" | "usecolortheme" | "usefonttheme" | "useinnertheme" | "useoutertheme" => {
            "themes"
        }
        "definecolor" | "providecolor" | "colorlet" => "colors",
        "setmainfont" | "setsansfont" | "setmonofont" | "setCJKmainfont" => "fonts",
        "hypersetup" | "graphicspath" | "usetikzlibrary" | "tikzset" | "pgfplotsset" | "lstset"
        | "sisetup" | "setlist" | "captionsetup" => "settings",
        _ => return None,
    })
}
