//! Options stored by the six tcolorbox environment factories.
//!
//! TeX Live `tcolorbox.sty`, `__tcobox_new_tcolorbox:w` and
//! `__tcobox_new_TColorBox:w` pass the final group to `\tcolorbox` unchanged.
//! Only outer comma boundaries of known data keys are editable. Initializer
//! options, argument specifications, defaults and values retain their bytes,
//! including parameter references forwarded to the new environment.

use crate::parse_context::ParseContext;
use crate::source_analysis::SourceAnalysis;
use crate::{CompiledConfig, FormatError, syntax};
use std::borrow::Cow;

fn signature(name: &str) -> Option<&'static [u8]> {
    match name {
        "newtcolorbox" | "renewtcolorbox" => Some(b"omoom"),
        "NewTColorBox" | "RenewTColorBox" | "DeclareTColorBox" | "ProvideTColorBox" => {
            Some(b"ommm")
        }
        _ => None,
    }
}

pub(super) fn is_active(source: &str, config: &CompiledConfig) -> bool {
    let settings = &config.config;
    settings.arguments.mode != crate::argument_layout::ArgumentsMode::Preserve
        && settings.arguments.split_commas
        && settings.breaks.enabled
        && (settings.arguments.mode == crate::argument_layout::ArgumentsMode::Expand
            || matches!(
                settings.wrap.mode,
                crate::wrap::WrapMode::Wrap
                    | crate::wrap::WrapMode::Rewrap
                    | crate::wrap::WrapMode::Stable
            ))
        && [
            "newtcolorbox",
            "renewtcolorbox",
            "NewTColorBox",
            "RenewTColorBox",
            "DeclareTColorBox",
            "ProvideTColorBox",
        ]
        .iter()
        .any(|name| source.contains(name))
}

pub(super) fn format<'s>(
    source: &'s str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<Cow<'s, str>, FormatError> {
    if !is_active(source, config) {
        return Ok(Cow::Borrowed(source));
    }
    let parsed = parsing.snapshot(source, false, false)?;
    let analysis = parsed.analysis(&config.config);
    let settings = &config.config;
    let calls = super::command_rules::PackageCalls {
        source,
        config,
        analysis: &analysis,
        protected: &parsed.protected,
    };
    let mut edits = super::EditPlan::new();
    let mut offset = 0;
    for line in source.split_inclusive('\n') {
        let at = offset + line.len() - line.trim_start_matches([' ', '\t']).len();
        offset += line.len();
        // Factories themselves are opaque tokens in the source model. Read
        // standalone headers, then prove the declaration and protection span.
        let Some((name, end)) = syntax::command_at(source, at) else {
            continue;
        };
        let Some(signature) = signature(name) else {
            continue;
        };
        if settings.arguments.rules.contains_key(name)
            || !calls.builtin(at, name, "tcolorbox")
            || !source[syntax::line_start(source, at)..at]
                .trim_matches([' ', '\t'])
                .is_empty()
            || settings.syntax.special.iter().any(|rule| rule.verbatim)
        {
            continue;
        }
        // The package reader checks literal names, arity (0--9), defaults and
        // supported fixed xparse argument specifications. Optional groups may
        // be absent, so the number of returned groups is deliberately variable.
        let Some(declaration) =
            crate::packages::environments::literal_box_declaration(source, name, end)
        else {
            continue;
        };
        let groups = crate::layout::signature_argument_ranges(
            source,
            end..declaration.end,
            signature.iter().copied(),
        );
        let Some(target) = groups.last() else {
            continue;
        };
        if target.end != declaration.end
            || source.as_bytes()[target.start] != b'{'
            || groups
                .iter()
                .any(|group| !matches!(source.as_bytes()[group.start], b'{' | b'['))
        {
            continue;
        }
        let line_start = syntax::line_start(source, at);
        let line_end = syntax::line_end(source, at);
        if target.end > line_end
            || source[at..target.end].contains(['%', '\n', '\r'])
            || !(source[target.end..line_end].trim().is_empty()
                || source[target.end..line_end].trim().starts_with('%'))
            || settings.arguments.mode != crate::argument_layout::ArgumentsMode::Expand
                && super::column(&source[line_start..line_end], settings.indent.width)
                    <= settings.layout.columns
        {
            continue;
        }
        // Package-owned definition arguments can be protected, with adjacent
        // groups merged. An enclosing directive, definition or verbatim region
        // cannot use this narrowly matched argument-boundary exception.
        if parsed
            .protected
            .iter()
            .filter(|range| range.start < target.end && at < range.end)
            .any(|range| range.start < at || range.end > declaration.end)
        {
            continue;
        }
        let count =
            declaration.arguments.arguments + usize::from(declaration.arguments.optional_arguments);
        let body = &source[target.start + 1..target.end - 1];
        if !literal_options(body, count, &analysis, config) {
            continue;
        }
        let prefix = &source[line_start..at];
        let unit = settings.indent.unit("mandatory-argument", "argument");
        if settings.indent.maximum.is_some_and(|max| {
            super::column(&format!("{prefix}{unit}"), settings.indent.width) > max
        }) {
            continue;
        }
        let newline = if source[line_start..line_end].ends_with("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        if let Some(text) = super::format_key_entries(source, target.clone(), config, newline) {
            edits.replace(target.clone(), text);
        }
    }
    edits.apply_borrowing(source)
}

fn parameter(value: &str, count: usize) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 2
        && bytes[0] == b'#'
        && (b'1'..=b'9').contains(&bytes[1])
        && usize::from(bytes[1] - b'0') <= count
}

fn literal_value(value: &str, count: usize) -> bool {
    let mut cursor = 0;
    while cursor < value.len() {
        let rest = &value[cursor..];
        if rest.starts_with('#') {
            if rest.len() < 2
                || !rest.as_bytes()[1].is_ascii_digit()
                || !parameter(&rest[..2], count)
            {
                return false;
            }
            cursor += 2;
        } else {
            let ch = rest.chars().next().expect("value character");
            if !(ch.is_alphanumeric() || " \t{},.!:;?'\"()-+*/=<>".contains(ch)) {
                return false;
            }
            cursor += ch.len_utf8();
        }
    }
    true
}

fn font_value(value: &str, analysis: &SourceAnalysis<'_>, config: &CompiledConfig) -> bool {
    let value = if value.starts_with('{')
        && syntax::balanced_end(value, 0, b'{', b'}') == Some(value.len())
    {
        value[1..value.len() - 1].trim()
    } else {
        value
    };
    let mut cursor = 0;
    let mut any = false;
    while cursor < value.len() {
        cursor += value[cursor..].len() - value[cursor..].trim_start_matches([' ', '\t']).len();
        if cursor == value.len() {
            break;
        }
        let Some((name, end)) = syntax::command_at(value, cursor) else {
            return false;
        };
        if !matches!(
            name,
            "bfseries"
                | "mdseries"
                | "itshape"
                | "upshape"
                | "slshape"
                | "scshape"
                | "normalfont"
                | "rmfamily"
                | "sffamily"
                | "ttfamily"
                | "tiny"
                | "scriptsize"
                | "footnotesize"
                | "small"
                | "normalsize"
                | "large"
                | "Large"
                | "LARGE"
                | "huge"
                | "Huge"
        ) || analysis.declared_commands().contains(name)
            || config.config.syntax.commands.contains_key(name)
            || config
                .config
                .protect
                .commands
                .iter()
                .any(|command| command == name)
        {
            return false;
        }
        cursor = end;
        any = true;
    }
    any
}

fn literal_options(
    body: &str,
    count: usize,
    analysis: &SourceAnalysis<'_>,
    config: &CompiledConfig,
) -> bool {
    let entries = crate::packages::keys::definition_entries(body);
    entries.len() >= 2
        && entries.into_iter().all(|range| {
            let field = body[range].trim_matches([' ', '\t']);
            let field = field
                .strip_suffix(',')
                .unwrap_or(field)
                .trim_end_matches([' ', '\t']);
            let Some((key, value)) = field.split_once('=') else {
                return matches!(field, "breakable" | "enhanced" | "sharp corners")
                    || parameter(field, count);
            };
            let value = value.trim_matches([' ', '\t']);
            let key = key.trim_end_matches([' ', '\t']);
            if value.is_empty() {
                return false;
            }
            if matches!(key, "fonttitle" | "fontupper" | "fontlower")
                && font_value(value, analysis, config)
            {
                return true;
            }
            matches!(
                key,
                "colback"
                    | "colframe"
                    | "colupper"
                    | "collower"
                    | "coltitle"
                    | "boxrule"
                    | "arc"
                    | "left"
                    | "right"
                    | "top"
                    | "bottom"
                    | "title"
                    | "breakable"
                    | "enhanced"
                    | "sharp corners"
                    | "before skip"
                    | "after skip"
                    | "opacityback"
                    | "opacityframe"
                    | "before upper"
                    | "after upper"
                    | "width"
                    | "fonttitle"
                    | "fontupper"
                    | "fontlower"
            ) && literal_value(value, count)
        })
}
