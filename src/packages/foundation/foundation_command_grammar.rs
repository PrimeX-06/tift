//! Delimited package arguments that must stay opaque to outer row/column scans.

use crate::syntax;
use crate::trivia;

pub fn etoolbox_branches(
    source: &str,
    block: &syntax::SharedBlock,
    config: &crate::CompiledConfig,
    analysis: &crate::source_analysis::SourceAnalysis<'_>,
    protected: &[std::ops::Range<usize>],
) -> Option<std::ops::Range<usize>> {
    let name = block.name.as_str();
    if analysis.declared_commands().contains(name)
        || config.config.syntax.commands.contains_key(name)
        || !analysis
            .model()
            .invocation_context_at(block.begin.start)
            .has_package("etoolbox")
    {
        return None;
    }
    let toggle = name == "iftoggle";
    let arity = if toggle { 3 } else { 4 };
    let args = crate::layout::signature_argument_ranges(
        source,
        block.begin.end..block.end.end,
        std::iter::repeat_n(b'm', arity),
    );
    let [.., yes, no] = args.as_slice() else {
        return None;
    };
    if args.len() != arity {
        return None;
    }
    for branch in [yes, no] {
        if source.as_bytes()[branch.start] != b'{'
            || !source[syntax::line_start(source, branch.start)..branch.start]
                .trim_matches([' ', '\t'])
                .is_empty()
        {
            return None;
        }
    }
    if toggle {
        let key = source[args[0].clone()]
            .strip_prefix('{')?
            .strip_suffix('}')?;
        let span = block.begin.start..syntax::line_end(source, no.end);
        if key.is_empty()
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'@'))
            || config.config.protect.commands.iter().any(|cmd| cmd == name)
            || config.config.arguments.rules.contains_key(name)
            || config.config.breaks.rules.contains_key(name)
            || analysis
                .model()
                .invocation_rule(block.begin.start)
                .is_some_and(|r| r.origin != crate::source_model::RuleOrigin::Builtin)
            || syntax::overlaps(&span, protected)
            || source[span.clone()].contains('%')
            || !source[syntax::line_start(source, span.start)..span.start]
                .trim()
                .is_empty()
            || !source[no.end..span.end].trim().is_empty()
            || [args[0].end..yes.start, yes.end..no.start]
                .iter()
                .any(|gap| {
                    let gap = &source[gap.clone()];
                    gap.bytes().filter(|&b| b == b'\n').count() != 1 || !gap.trim().is_empty()
                })
            || [yes, no].iter().any(|branch| {
                let body = &source[branch.start + 1..branch.end - 1];
                body.contains(['\n', '\r', '{', '}', '\\', '#', '^']) || body.trim().is_empty()
            })
        {
            return None;
        }
    }
    Some(yes.start..no.end)
}

/// Citation arguments and bibliography customization commands from biblatex.
/// Explicit user declarations replace these defaults through the normal table.
pub fn default_biblatex_commands() -> std::collections::BTreeMap<String, crate::config::CommandRule>
{
    use crate::config::CommandRule;
    let mut commands = std::collections::BTreeMap::new();
    for name in [
        "cite",
        "Cite",
        "parencite",
        "Parencite",
        "footcite",
        "footcitetext",
        "textcite",
        "Textcite",
        "smartcite",
        "Smartcite",
        "autocite",
        "Autocite",
        "supercite",
        "fullcite",
        "footfullcite",
        "citeauthor",
        "Citeauthor",
        "citetitle",
        "citeyear",
        "citeyearpar",
        "citedate",
        "citeurl",
        "volcite",
        "pvolcite",
        "fvolcite",
        "ftvolcite",
        "svolcite",
        "tvolcite",
        "avolcite",
    ] {
        commands.insert(
            name.into(),
            CommandRule {
                arguments: Some(if name.contains("volcite") { 2 } else { 1 }),
                optional_arguments: true,
                ..Default::default()
            },
        );
    }
    for name in [
        "cites",
        "Cites",
        "parencites",
        "Parencites",
        "footcites",
        "footcitetexts",
        "textcites",
        "Textcites",
        "smartcites",
        "Smartcites",
        "autocites",
        "Autocites",
        "supercites",
    ] {
        commands.insert(
            name.into(),
            CommandRule {
                arguments: None,
                optional_arguments: true,
                ..Default::default()
            },
        );
    }
    super::extend_commands(&mut commands, BIBLATEX_COMMANDS);
    commands
}

fn default_package_commands() -> std::collections::BTreeMap<String, crate::config::CommandRule> {
    use crate::config::CommandRule;
    let mut commands = default_biblatex_commands();
    super::add_extra_commands(&mut commands);
    for (name, shape) in [
        // natbib citations read two optional notes before the citation keys.
        ("citet", "oom"),
        ("citep", "oom"),
        ("citeauthor", "oom"),
        ("citeyear", "oom"),
        // etoolbox targets are single TeX tokens or braced control sequences.
        ("patchcmd", "ommmmm"),
        ("apptocmd", "ommmm"),
        ("pretocmd", "ommmm"),
        ("ifpatchable", "mmmm"),
        ("appto", "mm"),
        ("preto", "mm"),
    ] {
        commands.insert(
            name.into(),
            CommandRule {
                arguments: Some(shape.bytes().filter(|&slot| slot == b'm').count()),
                optional_arguments: shape.contains('o'),
                ..Default::default()
            },
        );
    }
    super::extend_commands(&mut commands, PACKAGE_COMMANDS);
    commands
}

pub fn builtin_command_rule(name: &str) -> Option<&'static crate::config::CommandRule> {
    static COMMANDS: std::sync::OnceLock<
        std::collections::BTreeMap<String, crate::config::CommandRule>,
    > = std::sync::OnceLock::new();
    COMMANDS
        .get_or_init(default_package_commands)
        .get(name.trim_end_matches('*'))
        .or_else(|| crate::document_environments::command_rule(name))
}

fn separated_star(source: &str, name: &str, end: usize) -> bool {
    !name.ends_with('*') && source.as_bytes().get(trivia::skip(source, end)) == Some(&b'*')
}

/// Complete call shapes used when measuring standalone kernel declarations.
pub fn declaration_signature(source: &str, name: &str, end: usize) -> Option<&'static str> {
    match name {
        "setlength" | "addtolength" | "settowidth" | "settoheight" | "settodepth" => Some("mm"),
        "DeclareMathOperator" | "DeclareMathOperator*" | "newtheorem*" => Some("smm"),
        "put" => Some("r()m"),
        "newtheorem" => {
            let after_name = syntax::arguments::signature_end(source, end, "m")?;
            Some(
                if source.as_bytes().get(trivia::skip(source, after_name)) == Some(&b'[') {
                    "mom"
                } else {
                    "mmo"
                },
            )
        }
        _ => None,
    }
}

fn string_arguments(name: &str) -> Option<(&'static str, &'static str)> {
    Some(match name.trim_end_matches('*') {
        "StrLen" => ("mo", "mo"),
        "StrChar" | "StrLeft" | "StrRight" | "StrCount" | "StrGobbleLeft" | "StrGobbleRight"
        | "StrCompare" => ("mmo", "mmo"),
        "StrMid" => ("mmmo", "mmmo"),
        "StrBetween" | "StrSubstitute" => ("ommmo", "ommmo"),
        "StrBefore" | "StrBehind" | "StrDel" | "StrPosition" => ("ommo", "ommo"),
        "IfStrEq" | "IfBeginWith" | "IfEndWith" => ("mmmm", "mm"),
        "IfSubStr" => ("ommmm", "omm"),
        _ => return None,
    })
}

/// Ordered citation notes and delayed macro-patching arguments.
pub fn command_signature(source: &str, name: &str, end: usize) -> Option<&'static str> {
    if let Some((shape, _)) = string_arguments(name) {
        return Some(shape);
    }
    if name == "setbeamertemplate" {
        let after_name = syntax::arguments::signature_end(source, end, "m")?;
        return Some(
            if source.as_bytes().get(trivia::skip(source, after_name)) == Some(&b'[') {
                "mo"
            } else {
                "mm"
            },
        );
    }
    if let Some(shape) =
        algorithmic_block_signature(source, name, end).or_else(|| stored_kernel_signature(name))
    {
        return Some(shape);
    }
    if matches!(name.trim_end_matches('*'), "lipsum" | "lipsumexp") {
        return Some("o");
    }
    Some(match name.trim_end_matches('*') {
        "citet" | "citep" | "citeauthor" | "citeyear" => {
            if separated_star(source, name, end) {
                "moom"
            } else {
                "oom"
            }
        }
        "patchcmd" | "xpatchcmd" => "ommmmm",
        "@ifundefined" | "@ifpackageloaded" | "@ifclassloaded"
        // etoolbox.sty:130ff: one tested token/name, then two branch arguments.
        | "notbool" | "nottoggle" | "ifundef" | "ifcsundef" | "ifdef" | "ifcsdef" | "ifdefvoid"
        | "ifcsvoid" | "ifdefempty" | "ifcsempty" | "ifblank" | "ifstrempty" | "iftoggle"
        | "ifbool" => "mmm",
        "apptocmd" | "pretocmd" | "xapptocmd" | "xpretocmd" => "ommmm",
        "appto" | "preto"
        // lyluatex.sty:254--280 stores the display wrappers as source data;
        // lyenv only changes optional-argument dispatch for a literal name.
        | "lysetverbenv" => "mm",
        "ifpatchable" if name.ends_with('*') => "mmm",
        "@ifpackagewith" | "@ifclasswith"
        | "ifpatchable"
        | "ifstrequal" | "ifdefequal" | "ifcsequal" | "ifdefstring" | "ifcsstring" => "mmmm",
        "ifnumcomp" | "ifdimcomp" => "mmmmm",
        // KOMA-Script TOC hooks; titling.sty title/author/date hooks.
        "BeforeStartingTOC" | "AfterStartingTOC"
        | "lily" | "lilypond" => "om",
        "pretitle" | "posttitle" | "preauthor" | "postauthor" | "predate" | "postdate"
        // doc.sty:380--388 reads a comma list of control-sequence names.
        | "regexp" | "dirname" | "DoNotIndex"
        | "lyenv" => "m",
        _ => return subcaption_command_signature(source, name, end),
    })
}

pub fn is_metadata_command(name: &str) -> bool {
    string_arguments(name).is_some()
        || matches!(name, "algblockdefx" | "algcblockdefx")
        || stored_kernel_signature(name).is_some()
        || matches!(
            name.trim_end_matches('*'),
            "patchcmd"
                | "@ifundefined"
                | "@ifpackageloaded"
                | "@ifclassloaded"
                | "@ifpackagewith"
                | "@ifclasswith"
                | "xpatchcmd"
                | "xapptocmd"
                | "xpretocmd"
                | "setbeamertemplate"
                | "apptocmd"
                | "pretocmd"
                | "appto"
                | "preto"
                | "ifpatchable"
                | "BeforeStartingTOC"
                | "AfterStartingTOC"
                | "pretitle"
                | "posttitle"
                | "preauthor"
                | "postauthor"
                | "predate"
                | "postdate"
                | "regexp"
                | "dirname"
                | "DoNotIndex"
                | "lily"
                | "lilypond"
                | "lysetverbenv"
                | "lyenv"
        )
}

/// Recording sinks consume source data without executing a supplied TeX body.
/// Deferred hooks and patches have a different effect even though their stored
/// arguments are opaque while the registration command itself is parsed.
pub fn is_recording_command(name: &str) -> bool {
    matches!(
        name,
        "lily"
            | "lilypond"
            | "fakeverb"
            | "DescribeMacro"
            | "DescribeEnv"
            | "index"
            | "sindex"
            | "indexentry"
    )
}

/// Search/replacement tokens and appended code retain their source bytes.
/// Immediate success/failure branches remain available for nested formatting.
pub fn command_header_end(source: &str, name: &str, end: usize) -> Option<usize> {
    if let Some((_, data)) = string_arguments(name) {
        return syntax::arguments::signature_end(source, end, data);
    }
    if name == "setbeamertemplate" {
        return syntax::arguments::signature_end(
            source,
            end,
            command_signature(source, name, end)?,
        );
    }
    if let Some(shape) =
        algorithmic_block_signature(source, name, end).or_else(|| stored_kernel_signature(name))
    {
        return crate::syntax::arguments::signature_end(source, end, shape);
    }
    let shape = match name.trim_end_matches('*') {
        "patchcmd" | "xpatchcmd" => "ommm",
        "@ifundefined" | "@ifpackageloaded" | "@ifclassloaded" | "pretitle" | "posttitle"
        | "preauthor" | "postauthor" | "predate" | "postdate" | "regexp" | "dirname"
        | "DoNotIndex" | "lyenv" => "m",
        "apptocmd" | "pretocmd" | "xapptocmd" | "xpretocmd" => "omm",
        "ifpatchable" if separated_star(source, name, end) => "mm",
        "ifpatchable" if name.ends_with('*') => "m",
        "@ifpackagewith" | "@ifclasswith" | "appto" | "preto" | "ifpatchable" | "lysetverbenv" => {
            "mm"
        }
        "BeforeStartingTOC" | "AfterStartingTOC" | "lily" | "lilypond" => "om",
        _ => return subcaption_command_header_end(source, name, end),
    };
    // Incomplete calls do not establish a metadata boundary.
    crate::syntax::arguments::signature_end(source, end, command_signature(source, name, end)?)?;
    crate::syntax::arguments::signature_end(source, end, shape).filter(|&finish| finish > end)
}

pub fn command_data_ranges(
    source: &str,
    name: &str,
    cursor: usize,
) -> Option<Vec<std::ops::Range<usize>>> {
    if !matches!(name, "DeclareOption" | "DeclareOption*") {
        return None;
    }
    let mut start = trivia::skip(source, cursor);
    if name == "DeclareOption" {
        start = syntax::balanced_end(source, start, b'{', b'}')?;
        start = trivia::skip(source, start);
    }
    let finish = syntax::balanced_end(source, start, b'{', b'}')?;
    Some(std::iter::once(start + 1..finish - 1).collect())
}

// algorithmicx skips the starting text specification when the starting
// command name is empty. The closing command still has its own text.
fn algorithmic_block_signature(source: &str, name: &str, end: usize) -> Option<&'static str> {
    let (prefix, full, end_only) = match name {
        "algblockdefx" => ("o", "ommoomoom", "ommoom"),
        "algcblockdefx" => ("om", "ommmoomoom", "ommmoom"),
        _ => return None,
    };
    let at = trivia::skip(
        source,
        syntax::arguments::signature_end(source, end, prefix)?,
    );
    let empty = source.as_bytes().get(at) == Some(&b'{')
        && source.as_bytes().get(trivia::skip(source, at + 1)) == Some(&b'}');
    Some(if empty { end_only } else { full })
}

fn stored_kernel_signature(name: &str) -> Option<&'static str> {
    match name.trim_end_matches('*') {
        "xintdefinfix"
        | "DeclareTemplateCode" => Some("mmmmm"),
        // beamerbasetemplates.sty:51--63 stores the template body after
        // its element/name, argument count and optional default value.
        "defbeamertemplate"
        | "DeclareTextCommand" | "ProvideTextCommand" => Some("mmoom"),
        // bookcover.cls component selection separates type, part, optional
        // margins, and printable content. hologo remains a single logo name.
        "bookcovercomponent" => Some("mmom"),
        "DeclareOptionX"
        // Hook registrations store their replacement text for a later run.
        | "AddToHook" | "AddToHookNext" | "AddToHookWithArguments"
        | "defbibheading"
        | "KOMA@key" => Some("mom"),
        // LaTeX package/class option declarations and forwarding.
        "DeclareOption" if name.ends_with('*') => Some("m"),
        "newbookcovercomponenttype"
        | "renewbookcovercomponenttype"
        | "newnamebookcovercomponenttype"
        | "letnamebookcovercomponenttype"
        | "newbookcoverpart"
        | "renewbookcoverpart"
        | "newnamebookcoverpart"
        // inputenc stores the replacement tokens for the declared code point.
        | "DeclareUnicodeCharacter"
        | "DeclareOption"
        | "PassOptionsToPackage" | "PassOptionsToClass"
        | "defbibfilter" | "defbibcheck" | "defbibnote"
        | "ekvdefinekeys"
        | "displaycmd"
        // xpatch's named-format append/prepend operations store their patch.
        | "xapptonameformat" | "xpretonameformat" | "xapptobibmacro" | "xpretobibmacro" => Some("mm"),
        "ProcessOptions" => Some("o"),
        "DeclareHook"
        | "UseHook"
        | "RemoveFromHook"
        | "owneroftoc"
        | "DeclareNewLayer" | "DeclareLayer" | "RedeclareLayer"
        | "AtBeginSection" | "AtBeginSubsection" | "AtBeginSubsubsection"
        | "tsobj" => Some("om"),
        "DeclareHookRule"
        | "defbibenvironment"
        | "NewPitonEnvironment" | "RenewPitonEnvironment"
        | "DeclareTemplateInterface"
        | "makeoddfoot" | "makeevenfoot" | "makeoddhead" | "makeevenhead" => Some("mmmm"),
        "AtBeginDocument"
        | "AtEndDocument"
        | "AtEndOfPackage"
        | "AtEndOfClass"
        | "AfterEndPreamble"
        | "AtEndPreamble"
        | "BeforeBeginEnvironment"
        | "AfterEndEnvironment" => Some(if name.ends_with("Environment") {
            "mm"
        } else {
            "m"
        }),
        "hook_gput_code:nnn" | "hook_gput_next_code:nn" => Some(if name == "hook_gput_code:nnn" {
            "mmm"
        } else {
            "mm"
        }),
        "titlecontents" => Some("mommmmo"),
        "FamilyKey" => Some("ommm"),
        "TOCEntryStyleStartInitCode" | "TOCEntryStyleInitCode" | "TOCEntryStyleEndInitCode" => {
            Some("mm")
        }
        "changemenuelement"
        | "DeclarePairedDelimiter"
        | "reDeclarePairedDelimiterInnerWrapper"
        | "plIncludeInRelease" | "IncludeInRelease"
        | "SetForm" => Some("mmm"),
        "DeclareSubstanceProperty" => Some("moo"),
        "algcdefx" => Some("ommmoom"),
        "tsmacro" => Some("omm"),
        // The kernel stores this control-sequence name in its preamble list.
        "@onlypreamble"
        | "markdownSetup"
        | "setbookcover"
        | "ExecuteOptions"
        // biblatex's declaration languages contain replacement tokens and
        // regular expressions whose dollar signs are ordinary source data.
        | "DeclareSourcemap" | "DeclareStyleSourcemap"
        | "pdfstringdefDisableCommands"
        | "fakeverb"
        | "NoDescribeMacro" | "DescribeMacro" | "DescribeEnv" => Some("m"),
        "DeclarePairedDelimiterX" => Some("mommm"),
        "DeclarePairedDelimiterXPP" => Some("mommmmm"),
        "DeclareTextCommandDefault" | "ProvideTextCommandDefault" => Some("moom"),
        _ => None,
    }
}

/// Caption metadata stays opaque while the final content argument remains
/// available for ordinary group and nested-environment formatting.
pub fn subcaption_command_signature(source: &str, name: &str, end: usize) -> Option<&'static str> {
    Some(match name {
        "subfigure" | "subtable" | "subfloat" => "oom",
        "subcaptionbox*" => "moom",
        "subcaptionbox" if source.as_bytes().get(trivia::skip(source, end)) == Some(&b'*') => {
            "mmoom"
        }
        "subcaptionbox" => "omoom",
        _ => return None,
    })
}

/// The protected prefix stops before the final printable content argument.
pub fn subcaption_command_header_end(source: &str, name: &str, end: usize) -> Option<usize> {
    let mut cursor = end;
    match name {
        // subfigure.sty:210--236 and subfig.sty:319--354 take at most two
        // bracketed list-entry/caption arguments before the content token.
        "subfigure" | "subtable" | "subfloat" => {
            for _ in 0..2 {
                let start = trivia::skip(source, cursor);
                if source.as_bytes().get(start) != Some(&b'[') {
                    break;
                }
                cursor = syntax::balanced_end(source, start, b'[', b']')?;
            }
            if cursor == end {
                return None;
            }
        }
        // subcaption.dtx:237--238; caption.sty:454--470 reads
        // s o m o o m. The starred variant omits the list entry.
        "subcaptionbox" | "subcaptionbox*" => {
            let mut starred = name.ends_with('*');
            let start = trivia::skip(source, cursor);
            if !starred && source.as_bytes().get(start) == Some(&b'*') {
                starred = true;
                cursor = start + 1;
            }
            let start = trivia::skip(source, cursor);
            if !starred && source.as_bytes().get(start) == Some(&b'[') {
                cursor = syntax::balanced_end(source, start, b'[', b']')?;
            }
            cursor =
                syntax::arguments::simple_mandatory_end(source, trivia::skip(source, cursor), b"")?;
            for _ in 0..2 {
                let start = trivia::skip(source, cursor);
                if source.as_bytes().get(start) != Some(&b'[') {
                    break;
                }
                cursor = syntax::balanced_end(source, start, b'[', b']')?;
            }
        }
        _ => return None,
    }
    syntax::arguments::simple_mandatory_end(source, trivia::skip(source, cursor), b"")?;
    Some(cursor)
}

fn delimited_end(source: &str, start: usize, open: u8, close: u8) -> Option<usize> {
    if source.as_bytes().get(start) != Some(&open) {
        return None;
    }
    let mut cursor = start + 1;
    let mut depth = 1;
    while cursor < source.len() {
        match source.as_bytes()[cursor] {
            b'\\' => cursor = syntax::command_at(source, cursor)?.1,
            b'%' => {
                cursor = source[cursor..]
                    .find('\n')
                    .map_or(source.len(), |i| cursor + i + 1);
            }
            b'{' => cursor = syntax::balanced_end(source, cursor, b'{', b'}')?,
            byte if byte == close => {
                depth -= 1;
                cursor += 1;
                if depth == 0 {
                    return Some(cursor);
                }
            }
            byte if byte == open => {
                depth += 1;
                cursor += 1;
            }
            _ => cursor += source[cursor..].chars().next()?.len_utf8(),
        }
    }
    None
}

/// physics.sty:75,109 reads `s g o d() d||`. Internal alignment tokens
/// belong to those arguments even when they have no surrounding brace group.
pub fn physics_matrix_end(source: &str, name: &str, end: usize) -> Option<usize> {
    if !matches!(
        name.trim_end_matches('*'),
        "mqty" | "matrixquantity" | "smqty" | "smallmatrixquantity"
    ) {
        return None;
    }
    let mut cursor = end;
    let star = trivia::skip(source, cursor);
    if !name.ends_with('*') && source.as_bytes().get(star) == Some(&b'*') {
        cursor = star + 1;
    }
    let mut found = false;
    for (open, close) in [(b'{', b'}'), (b'[', b']'), (b'(', b')'), (b'|', b'|')] {
        let start = trivia::skip(source, cursor);
        if source.as_bytes().get(start) != Some(&open) {
            continue;
        }
        cursor = if open == b'{' || open == b'[' {
            syntax::balanced_end(source, start, open, close)?
        } else {
            delimited_end(source, start, open, close)?
        };
        found = true;
    }
    found.then_some(cursor)
}

pub fn single_physics_matrix(
    source: &str,
    end: usize,
    limit: usize,
) -> Option<std::ops::Range<usize>> {
    let mut start = trivia::skip(source, end);
    if source.as_bytes().get(start) == Some(&b'*') {
        start = trivia::skip(source, start + 1);
    }
    let close = match *source.as_bytes().get(start)? {
        b'(' => b')',
        b'[' => b']',
        b'{' => b'}',
        b'|' => b'|',
        _ => return None,
    };
    let open = source.as_bytes()[start];
    let finish = if matches!(open, b'{' | b'[') {
        syntax::balanced_end(source, start, open, close)?
    } else {
        delimited_end(source, start, open, close)?
    };
    (finish == limit).then_some(start..finish)
}

const BIBLATEX_COMMANDS: &[(&str, usize, bool)] = &[
    ("addbibresource", 1, true),
    ("addglobalbib", 1, true),
    ("addsectionbib", 1, true),
    ("nocite", 1, false),
    ("printbibliography", 0, true),
    ("printbibheading", 0, true),
    ("printbiblist", 1, true),
    ("ExecuteBibliographyOptions", 1, true),
    ("DeclareBibliographyDriver", 2, false),
    ("DeclareFieldFormat", 2, true),
    ("DeclareNameFormat", 2, true),
    ("DeclareListFormat", 2, true),
    ("DeclareIndexFieldFormat", 2, true),
    ("DeclareIndexNameFormat", 2, true),
    ("DeclareIndexListFormat", 2, true),
    ("DeclareBibliographyAlias", 2, false),
    ("DeclareFieldAlias", 2, true),
    ("DeclareNameAlias", 2, true),
    ("DeclareListAlias", 2, true),
    ("defbibheading", 2, true),
    ("defbibenvironment", 4, false),
    ("defbibfilter", 2, false),
    ("defbibcheck", 2, false),
    ("defbibnote", 2, false),
    ("DeclareSourcemap", 1, false),
    ("DeclareStyleSourcemap", 1, false),
    ("DeclareSortingTemplate", 2, false),
    ("DeclareRefcontext", 2, false),
    // biblatex.sty:10464--10553 accepts [keys] and an optional braced name.
    // This table limits adjacent braced arguments without requiring them.
    ("newrefcontext", 1, true),
    ("localrefcontext", 1, true),
    ("endrefcontext", 0, false),
    ("assignrefcontextcats", 1, true),
    ("assignrefcontextentries", 1, true),
    ("assignrefcontextkeyws", 1, true),
    // Annotation predicates consume their true/false branches; accessors
    // only take bracketed field/annotation-name options.
    ("iffieldannotation", 3, true),
    ("hasfieldannotation", 2, true),
    ("getfieldannotation", 0, true),
    ("AtEveryBibitem", 1, false),
    ("AtEveryCitekey", 1, false),
    ("AtBeginBibliography", 1, false),
];

const PACKAGE_COMMANDS: &[(&str, usize, bool)] = &[
    // adjustbox commands collect their final content argument.
    ("adjustbox", 2, false),
    ("adjustboxset", 1, false),
    ("adjustimage", 2, false),
    ("adjincludegraphics", 1, true),
    ("minsizebox", 3, false),
    ("maxsizebox", 3, false),
    // mdframed and changepage configuration.
    ("mdfsetup", 1, false),
    ("mdfdefinestyle", 2, false),
    ("changepage", 9, false),
    ("changetext", 5, false),
    ("checkoddpage", 0, false),
    // multicol's explicit break supports an optional break penalty.
    ("columnbreak", 0, true),
    // tasks configuration and an explicit new-row command.
    ("settasks", 1, false),
    ("startnewitemline", 0, false),
    // csquotes plain, text and integrated citation variants.
    ("enquote", 1, false),
    ("foreignquote", 2, false),
    ("hyphenquote", 2, false),
    ("textquote", 1, true),
    ("blockquote", 1, true),
    ("foreigntextquote", 2, true),
    ("hyphentextquote", 2, true),
    ("foreignblockquote", 2, true),
    ("hyphenblockquote", 2, true),
    ("textcquote", 2, true),
    ("blockcquote", 2, true),
    ("foreigntextcquote", 3, true),
    ("hyphentextcquote", 3, true),
    ("foreignblockcquote", 3, true),
    ("hyphenblockcquote", 3, true),
    // pdfpages keeps page/merge options attached to the filename argument.
    ("includepdf", 1, true),
    ("includepdfmerge", 1, true),
    // soul's text decorators consume one text argument. Following braces
    // belong to the surrounding paragraph, rather than another argument.
    ("ul", 1, false),
    ("st", 1, false),
    ("hl", 1, false),
    ("so", 1, false),
    ("caps", 1, false),
    ("setul", 2, false),
    ("setulcolor", 1, false),
    ("setstcolor", 1, false),
    ("sethlcolor", 1, false),
    // Kernel line-breaking and page-breaking controls.
    ("linebreak", 0, true),
    ("nolinebreak", 0, true),
    ("pagebreak", 0, true),
    ("nopagebreak", 0, true),
    ("newpage", 0, false),
    ("clearpage", 0, false),
    ("cleardoublepage", 0, false),
    ("hyphenation", 1, false),
    ("discretionary", 3, false),
    // Text accents and accent composition commands.
    ("'", 1, false),
    ("`", 1, false),
    ("^", 1, false),
    ("\"", 1, false),
    ("~", 1, false),
    ("=", 1, false),
    (".", 1, false),
    ("u", 1, false),
    ("v", 1, false),
    ("H", 1, false),
    ("c", 1, false),
    ("k", 1, false),
    ("b", 1, false),
    ("d", 1, false),
    ("r", 1, false),
    ("textcircled", 1, false),
    ("textcompwordmark", 0, false),
    ("textcopyright", 0, false),
    ("textregistered", 0, false),
    ("texttrademark", 0, false),
    ("textdegree", 0, false),
    ("textbullet", 0, false),
    ("textellipsis", 0, false),
    ("textemdash", 0, false),
    ("textendash", 0, false),
    ("textbackslash", 0, false),
    ("textasciitilde", 0, false),
    ("textasciicircum", 0, false),
    ("textunderscore", 0, false),
    ("textbar", 0, false),
    ("textless", 0, false),
    ("textgreater", 0, false),
    ("kvsetkeys", 2, false),
    ("kv@define@key", 3, true),
    ("hologo", 1, false),
    ("Hologo", 1, false),
];
