//! Package commands and environment headers with literal option lists.

mod environment_options;
mod minted;
mod selected_options;

use crate::edit_plan::EditPlan;
use crate::parse_context::ParseContext;
use crate::{CompiledConfig, FormatError, packages, syntax};
use std::ops::Range;

pub(super) fn is_active(source: &str, config: &CompiledConfig) -> bool {
    let arguments = &config.config.arguments;
    arguments.mode != crate::argument_layout::ArgumentsMode::Preserve
        && arguments.split_commas
        && (arguments.mode == crate::argument_layout::ArgumentsMode::Expand
            || config.config.wrap.mode != crate::wrap::WrapMode::Preserve)
        && (environment_options::is_active(source)
            || minted::is_active(source)
            || selected_options::is_active(source)
            || source.contains(r"\setmainfont")
            || source.contains(r"\DeclareAcronym")
            || source.contains(r"\begin{mdframed}")
            || source.contains(r"\printbibliography"))
}

#[expect(
    clippy::too_many_lines,
    reason = "Package-specific option recognition and coordinated edit application belong to this dispatcher."
)]
pub(super) fn format<'s>(
    source: &'s str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<std::borrow::Cow<'s, str>, FormatError> {
    let parsed = parsing.snapshot(source, false, false)?;
    let analysis = parsed.analysis(&config.config);
    let mut edits = EditPlan::new();
    for crate::parse_context::Control {
        token, name, end, ..
    } in parsed.controls(&analysis)
    {
        let at = token.span.start;
        let (package, signature, argument_start) = match name {
            "setmainfont" => ("fontspec", "ogo", end),
            "DeclareAcronym" => ("acro", "gg", end),
            "printbibliography" => ("biblatex", "o", end),
            "begin" if source[end..].starts_with("{mdframed}") => {
                let env = "mdframed";
                if analysis.declared_environments().contains(env)
                    || config.config.syntax.environment_arguments.contains_key(env)
                    || config
                        .config
                        .protect
                        .environments
                        .iter()
                        .any(|name| name == env)
                    || config
                        .config
                        .protect
                        .file_contents
                        .iter()
                        .any(|name| name == env)
                    || config
                        .config
                        .arguments
                        .rules
                        .contains_key("begin{mdframed}")
                    || analysis.declared_commands().contains(env)
                {
                    continue;
                }
                ("mdframed", "o", end + "{mdframed}".len())
            }
            _ => continue,
        };
        if config.config.arguments.rules.contains_key(name)
            || !super::repeated::known_call(
                source,
                at,
                name,
                package,
                config,
                &analysis,
                &parsed.protected,
            )
        {
            continue;
        }
        let line = &source[..syntax::line_end(source, at)];
        let groups = crate::layout::signature_argument_ranges(
            line,
            argument_start..line.len(),
            signature.bytes(),
        );
        let group = match groups.as_slice() {
            [group] if signature == "o" && source.as_bytes()[group.start] == b'[' => group,
            [id, group]
                if signature != "o"
                    && source[id.clone()].starts_with('{')
                    && source[group.clone()].starts_with(if package == "acro" {
                        '{'
                    } else {
                        '['
                    }) =>
            {
                group
            }
            _ => continue,
        };
        let tail = line[group.end..].trim();
        if !(tail.is_empty() || tail.starts_with('%'))
            || source[argument_start..group.start].contains(['%', '\\', '#', '^'])
        {
            continue;
        }
        if !super::command_rules::operand_protection(&parsed.protected, &groups, at..group.end) {
            continue;
        }
        let start = syntax::line_start(source, at);
        if config.config.arguments.mode != crate::argument_layout::ArgumentsMode::Expand
            && super::column(&source[start..group.end], config.config.indent.width)
                <= config.config.layout.columns
        {
            continue;
        }
        if let Some(text) = render(
            source,
            group,
            &source[start..at],
            line.ends_with("\r\n"),
            package,
            config,
        ) {
            edits.replace(group.start + 1..group.end - 1, text);
        }
    }
    for (range, replacement) in minted::edits(source, config, parsing)?
        .into_iter()
        .chain(environment_options::edits(source, config, parsing)?)
        .chain(selected_options::edits(source, config, parsing)?)
    {
        edits.replace(range, replacement);
    }
    edits.resolve_first_wins().apply_borrowing(source)
}

fn render(
    source: &str,
    group: &Range<usize>,
    base: &str,
    crlf: bool,
    package: &str,
    config: &CompiledConfig,
) -> Option<String> {
    let body = &source[group.start + 1..group.end - 1];
    if body.contains(['[', ']', '$', '&', '~'])
        || !config.config.syntax.entry_short_verbs.is_empty()
        || config
            .config
            .syntax
            .special
            .iter()
            .any(|rule| rule.verbatim)
    {
        return None;
    }
    let entries = packages::keys::definition_entries(body);
    if entries.len() < 2 {
        return None;
    }
    let kind = if source.as_bytes()[group.start] == b'[' {
        "optional-argument"
    } else {
        "mandatory-argument"
    };
    let inner = format!("{base}{}", config.config.indent.unit(kind, "argument"));
    if config
        .config
        .indent
        .maximum
        .is_some_and(|max| super::column(&inner, config.config.indent.width) > max)
    {
        return None;
    }
    let newline = if crlf { "\r\n" } else { "\n" };
    let mut out = String::new();
    for entry in entries {
        let spelling = body[entry].trim_matches([' ', '\t']);
        let field = spelling.strip_suffix(',').unwrap_or(spelling);
        let key = field
            .split_once('=')
            .map_or(field, |(key, _)| key)
            .trim_end_matches([' ', '\t']);
        if !editable_key(package, key)
            || spelling.contains(['%', '#', '^'])
            || spelling.contains('\\')
                && !(package == "acro" && config.config.breaks.enabled && acronym_value(key, field))
        {
            return None;
        }
        out.push_str(newline);
        out.push_str(&inner);
        out.push_str(spelling);
    }
    out.push_str(newline);
    out.push_str(base);
    Some(out)
}

fn acronym_value(key: &str, field: &str) -> bool {
    let Some((_, value)) = field.split_once('=') else {
        return false;
    };
    match key {
        "short-format" | "long-format" => matches!(
            value.trim(),
            r"\scshape" | r"\itshape" | r"\bfseries" | r"\emph"
        ),
        "short" | "long" => value.split(r"\TeX\ ").all(|part| !part.contains('\\')),
        _ => false,
    }
}

// These readers also accept code hooks and extension-defined keys. Only the
// documented data options qualify for whitespace changes at comma boundaries.
fn editable_key(package: &str, key: &str) -> bool {
    match package {
        "mdframed" => matches!(
            key,
            "linewidth"
                | "innerlinewidth"
                | "middlelinewidth"
                | "outerlinewidth"
                | "roundcorner"
                | "skipabove"
                | "skipbelow"
                | "leftmargin"
                | "rightmargin"
                | "innermargin"
                | "outermargin"
                | "innerleftmargin"
                | "innerrightmargin"
                | "innertopmargin"
                | "innerbottommargin"
                | "splittopskip"
                | "splitbottomskip"
                | "linecolor"
                | "backgroundcolor"
                | "fontcolor"
                | "frametitle"
                | "firstframetitle"
                | "frametitlebackgroundcolor"
                | "frametitlefontcolor"
                | "topline"
                | "bottomline"
                | "leftline"
                | "rightline"
                | "hidealllines"
                | "shadow"
                | "shadowcolor"
        ),
        "biblatex" => matches!(
            key,
            "section"
                | "segment"
                | "type"
                | "nottype"
                | "subtype"
                | "notsubtype"
                | "keyword"
                | "notkeyword"
                | "category"
                | "notcategory"
                | "filter"
                | "check"
                | "heading"
                | "env"
                | "title"
                | "label"
                | "prenote"
                | "postnote"
                | "resetnumbers"
                | "omitnumbers"
        ),
        _ => super::declaration_records::literal_glossary_key(key),
    }
}
