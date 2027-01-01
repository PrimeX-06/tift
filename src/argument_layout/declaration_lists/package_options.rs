//! One-line package declarations whose option reader trims top-level comma separators.

use crate::{CompiledConfig, packages, source_analysis::SourceAnalysis, syntax};
use std::ops::Range;

use super::super::command_rules::{PackageRule, package_rules};

struct OptionList {
    delimiters: &'static [u8],
    target: usize,
    trailing_optional: bool,
}

package_rules! {
    rule, has_option_list, OptionList;
    "lstdefinestyle" => ("listings", "omom", OptionList { delimiters: b"{{", target: 1, trailing_optional: false }),
    "sisetup" => ("siunitx", "g", OptionList { delimiters: b"{", target: 0, trailing_optional: false }),
    "smartdiagramset" => ("smartdiagram", "g", OptionList { delimiters: b"{", target: 0, trailing_optional: false }),
    "declaretheorem" => ("thmtools", "ogo", OptionList { delimiters: b"[{", target: 0, trailing_optional: true }),
    "declaretheoremstyle" => ("thmtools", "om", OptionList { delimiters: b"[{", target: 0, trailing_optional: false }),
    "newacronym" => ("glossaries", "oggg", OptionList { delimiters: b"[{{{", target: 0, trailing_optional: false }),
}

pub(super) fn package(name: &str) -> Option<&'static str> {
    rule(name).map(|rule| rule.package)
}

pub(super) fn signature(name: &str) -> Option<&'static [u8]> {
    rule(name).map(|rule| rule.signature.as_bytes())
}

pub(super) fn is_active(source: &str, config: &CompiledConfig) -> bool {
    config.config.arguments.split_commas
        && (source.contains(r"\smartdiagramset")
            || (config.config.arguments.mode == crate::argument_layout::ArgumentsMode::Expand
                || config.config.wrap.mode != crate::wrap::WrapMode::Preserve)
                && has_option_list(source))
}

fn selected_group<'a>(
    source: &str,
    rule: &PackageRule<OptionList>,
    groups: &'a [Range<usize>],
) -> Option<&'a Range<usize>> {
    let options = &rule.kind;
    if groups.len() != options.delimiters.len()
        || groups
            .iter()
            .zip(options.delimiters)
            .any(|(group, &open)| source.as_bytes()[group.start] != open)
        || options.trailing_optional
            && source[crate::trivia::skip(source, groups.last()?.end)..].starts_with('[')
    {
        return None;
    }
    groups.get(options.target)
}

pub(super) fn format(
    source: &str,
    token: &syntax::LayoutToken,
    groups: &[Range<usize>],
    protected: &[Range<usize>],
    analysis: &SourceAnalysis<'_>,
    config: &CompiledConfig,
) -> Option<(Range<usize>, String)> {
    let at = token.span.start;
    let name = &source[at + 1..token.span.end];
    let rule = rule(name)?;
    let settings = &config.config;
    let custom = settings.arguments.rules.get(name);
    let mode = custom
        .and_then(|r| r.mode)
        .unwrap_or(settings.arguments.mode);
    if mode == crate::argument_layout::ArgumentsMode::Preserve
        || custom.is_some_and(|r| {
            r.split_commas == Some(false)
                || r.optional_argument.is_some()
                || r.mandatory_argument.unwrap_or(0) != 0
        })
    {
        return None;
    }
    let last = groups.last()?;
    let line_start = syntax::line_start(source, at);
    let line = &source[at..syntax::line_end(source, at)];
    let width = |text: &str| super::super::column(text, settings.indent.width);
    if !settings.arguments.split_commas
        || !settings.breaks.enabled
        || mode != crate::argument_layout::ArgumentsMode::Expand
            && (name != "smartdiagramset" && settings.wrap.mode == crate::wrap::WrapMode::Preserve
                || width(&source[line_start..last.end]) <= settings.layout.columns)
        || last.end > at + line.trim_end_matches(['\r', '\n']).len()
        || !super::super::repeated::known_call(
            source,
            at,
            name,
            rule.package,
            config,
            analysis,
            protected,
        )
        || !settings.syntax.entry_short_verbs.is_empty()
        || settings.syntax.special.iter().any(|rule| rule.verbatim)
        || source[at..last.end].contains(['%', '#', '^'])
    {
        return None;
    }
    let target = selected_group(source, rule, groups)?;
    if !super::super::command_rules::operand_protection(protected, groups, at..last.end) {
        return None;
    }
    let tail = source[last.end..syntax::line_end(source, last.end)].trim();
    if !(tail.is_empty() || tail.starts_with('%')) {
        return None;
    }
    let prefix = &source[line_start..at];
    let newline = if line.ends_with("\r\n") { "\r\n" } else { "\n" };
    let kind = if source.as_bytes()[target.start] == b'{' {
        "mandatory-argument"
    } else {
        "optional-argument"
    };
    if settings.indent.maximum.is_some_and(|max| {
        width(&format!(
            "{prefix}{}",
            settings.indent.unit(kind, "argument")
        )) > max
    }) || !literal_entries(
        name,
        &source[target.start + 1..target.end - 1],
        analysis,
        config,
    ) {
        return None;
    }
    let text = super::super::format_key_entries(source, target.clone(), config, newline)?;
    if name == "smartdiagramset"
        && settings.alignment.enabled
        && custom
            .and_then(|r| r.align_equals)
            .unwrap_or_else(|| settings.align_equals())
        && let Some(aligned) =
            super::super::align_group_equals(&text, config, Some(settings.layout.columns), Some(0))
    {
        return Some((target.clone(), aligned));
    }
    Some((target.clone(), text))
}

fn literal_entries(
    name: &str,
    body: &str,
    analysis: &SourceAnalysis<'_>,
    config: &CompiledConfig,
) -> bool {
    let entries = packages::keys::definition_entries(body);
    entries.len() >= 2
        && entries.into_iter().all(|range| {
            let field = body[range].trim_matches([' ', '\t']);
            let field = field.strip_suffix(',').unwrap_or(field);
            let Some((key, value)) = field.split_once('=') else {
                return false;
            };
            let key = key.trim_end_matches([' ', '\t']);
            let value = value.trim_matches([' ', '\t']);
            if value.is_empty() || !literal_key(name, key) {
                return false;
            }
            // listings font selectors are common literal style values. Other control
            // sequences may invoke a custom reader or introduce an active delimiter.
            if matches!(name, "lstdefinestyle" | "declaretheoremstyle")
                && font_key(name, key)
                && font_selector_chain(value, analysis, config)
            {
                return true;
            }
            if name == "sisetup" {
                return siunitx_literal_value(key, value);
            }
            if name == "smartdiagramset" {
                // Color mixes use exclamation marks, including inside set color list.
                return value.split('!').all(safe_literal_value);
            }
            safe_literal_value(value)
        })
}

fn siunitx_literal_value(key: &str, value: &str) -> bool {
    if value.is_empty() || value.contains(['%', '#', '^', '$', '&', '~']) {
        return false;
    }
    let one_of = |choices: &[&str]| choices.contains(&value);
    match key {
        "separate-uncertainty"
        | "detect-all"
        | "parse-numbers"
        | "parse-units"
        | "retain-explicit-plus"
        | "retain-unity-mantissa"
        | "group-digits"
        | "tight-spacing"
        | "drop-exponent" => one_of(&["true", "false"]),
        "per-mode" => one_of(&["reciprocal", "symbol", "fraction", "power"]),
        "uncertainty-mode" => one_of(&["compact", "separate"]),
        "output-decimal-marker"
        | "input-decimal-markers"
        | "group-separator"
        | "group-minimum-digits"
        | "exponent-product"
        | "product-symbol"
        | "list-separator"
        | "range-phrase"
        | "range-units" => {
            value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b" \t{},.\\:+-*/=".contains(&byte))
                || matches!(value, r"{\,}" | r"{\;}")
        }
        _ => safe_literal_value(value),
    }
}

fn literal_key(name: &str, key: &str) -> bool {
    match name {
        "smartdiagramset" => matches!(
            key,
            "border color"
                | "set color list"
                | "uniform color list"
                | "back arrow disabled"
                | "back arrow distance"
                | "arrow color"
                | "arrow line width"
                | "arrow tip"
                | "module minimum width"
                | "module minimum height"
                | "module x sep"
                | "module y sep"
                | "module shape"
                | "text width"
                | "circular distance"
                | "descriptive items y sep"
        ),
        "lstdefinestyle" => {
            super::super::declaration_records::literal_glossary_key(key)
                && super::simple_listing_option(key)
        }
        "declaretheoremstyle" => matches!(
            key,
            "spaceabove"
                | "spacebelow"
                | "headfont"
                | "bodyfont"
                | "notefont"
                | "headpunct"
                | "postheadspace"
                | "headindent"
        ),
        _ => super::super::declaration_records::literal_glossary_key(key),
    }
}

fn font_key(name: &str, key: &str) -> bool {
    match name {
        "lstdefinestyle" => key.ends_with("style"),
        "declaretheoremstyle" => matches!(key, "headfont" | "bodyfont" | "notefont"),
        _ => false,
    }
}

fn font_selector_chain(
    value: &str,
    analysis: &SourceAnalysis<'_>,
    config: &CompiledConfig,
) -> bool {
    const SELECTORS: &[&str] = &[
        "ttfamily",
        "sffamily",
        "rmfamily",
        "normalfont",
        "bfseries",
        "mdseries",
        "itshape",
        "slshape",
        "scshape",
        "upshape",
        "tiny",
        "scriptsize",
        "footnotesize",
        "small",
        "normalsize",
        "large",
        "Large",
        "LARGE",
        "huge",
        "Huge",
    ];
    let mut cursor = 0;
    let mut any = false;
    while cursor < value.len() {
        let rest = value[cursor..].trim_start_matches([' ', '\t']);
        cursor = value.len() - rest.len();
        if cursor == value.len() {
            break;
        }
        if !rest.starts_with('\\') {
            return false;
        }
        let Some((command, end)) = syntax::command_at(value, cursor) else {
            return false;
        };
        if !SELECTORS.contains(&command)
            || analysis.declared_commands().contains(command)
            || config.config.syntax.commands.contains_key(command)
            || config.config.arguments.rules.contains_key(command)
            || config
                .config
                .protect
                .commands
                .iter()
                .any(|name| name == command)
        {
            return false;
        }
        cursor = end;
        any = true;
    }
    any
}

fn safe_literal_value(value: &str) -> bool {
    value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b" \t{},.-+:*/".contains(&b))
}
