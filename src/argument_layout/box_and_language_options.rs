//! Ordered adjustbox operations and hanging babel language declarations.

use super::command_rules::{PackageCalls, operand_protection};
use super::{ArgumentsMode, column, punctuation, trim_region};
use crate::edit_plan::RuleEdits;
use crate::parse_context::ParseContext;
use crate::wrap::WrapMode;
use crate::{CompiledConfig, FormatError, syntax};
use std::ops::Range;

pub(super) fn collect_edits(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<RuleEdits, FormatError> {
    let mut plan = RuleEdits::default();
    let settings = &config.config;
    let mode = settings.arguments.mode;
    if mode == ArgumentsMode::Preserve
        || !settings.arguments.split_commas
        || !settings.breaks.enabled
        || (mode == ArgumentsMode::Auto
            && matches!(settings.wrap.mode, WrapMode::Preserve | WrapMode::Unwrap))
        || !(source.contains(r"\adjustbox{") || source.contains(r"\babelprovide["))
        || !settings.syntax.entry_short_verbs.is_empty()
        || settings.syntax.special.iter().any(|rule| rule.verbatim)
        || source.contains(r"\catcode")
    {
        return Ok(plan);
    }
    let parsed = parsing.snapshot(source, false, false)?;
    let analysis = parsed.analysis(settings);
    if analysis.has_translation_risk() {
        return Ok(plan);
    }
    let calls = PackageCalls {
        source,
        config,
        analysis: &analysis,
        protected: &parsed.protected,
    };
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    for control in parsed.controls(&analysis) {
        let name = control.name;
        let at = control.token.span.start;
        let (package, signature) = match name {
            "adjustbox" => ("adjustbox", "mm"),
            "babelprovide" => ("babel", "om"),
            _ => continue,
        };
        if control.depth != 0
            || settings.arguments.rules.contains_key(name)
            || settings.arguments.commands.iter().any(|item| item == name)
            || settings.breaks.rules.contains_key(name)
            || !calls.builtin(at, name, package)
            || calls.conditional(at)
        {
            continue;
        }
        let groups = crate::layout::signature_argument_ranges(
            source,
            control.end..source.len(),
            signature.bytes(),
        );
        let [options, last] = groups.as_slice() else {
            continue;
        };
        let babel = name == "babelprovide";
        let start = syntax::line_start(source, at);
        let end = syntax::line_end(source, last.end);
        plan.reads.push(start.saturating_sub(1)..end);
        let prefix = &source[start..at];
        let base = &prefix[..prefix.len() - prefix.trim_start_matches([' ', '\t']).len()];
        let gap = &source[options.end..last.start];
        if options.start != control.end
            || !operand_protection(&parsed.protected, &groups, at..last.end)
            || source[options.start..last.end].contains('%')
            || (!babel && !gap.is_empty())
            || (babel
                && (base != prefix
                    || !source[last.end..end].trim().is_empty()
                    || !gap.trim().is_empty()
                    || gap.matches('\n').count() > 1
                    || !literal_language(&source[last.start + 1..last.end - 1])))
        {
            continue;
        }
        if mode == ArgumentsMode::Auto
            && !source[options.start..last.start].contains('\n')
            && column(
                source[start..end].lines().next().unwrap_or_default(),
                settings.indent.width,
            ) <= settings.layout.columns
        {
            continue;
        }
        let target = options.start..last.start;
        if let Some(output) = render(source, options, base, newline, babel, config)
            && source[target.clone()] != output
        {
            plan.edits.replace(target, output);
        }
    }
    Ok(plan)
}

fn literal_language(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn render(
    source: &str,
    options: &Range<usize>,
    base: &str,
    newline: &str,
    babel: bool,
    config: &CompiledConfig,
) -> Option<String> {
    let body = options.start + 1..options.end - 1;
    if source[body.clone()].contains(['\\', '#', '^', '$', '&', '~']) {
        return None;
    }
    let points = punctuation(source, body.clone(), &[])?.points;
    let mut commas = points
        .into_iter()
        .filter_map(|(at, byte)| (byte == b',').then_some(at));
    let first = commas.next()?;
    let indent = &config.config.indent;
    let mandatory = indent.unit("mandatory-argument", "argument");
    let continuation = format!("{base}{mandatory}");
    let mut inner = continuation.clone();
    if babel {
        inner.push_str(&indent.unit("optional-argument", "argument"));
    }
    if indent
        .maximum
        .is_some_and(|max| column(&inner, indent.width) > max)
    {
        return None;
    }
    let mut output = String::from(if babel { '[' } else { '{' });
    let mut start = body.start;
    for end in std::iter::once(first).chain(commas).chain([body.end]) {
        let entry = &source[trim_region(source, start..end)];
        let key = entry
            .split_once('=')
            .map_or(entry, |(key, _)| key.trim_end());
        if key.is_empty()
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b" ./_*-".contains(&b))
            || entry.contains(['\r', '\n'])
        {
            return None;
        }
        output.push_str(newline);
        output.push_str(&inner);
        output.push_str(entry);
        if end != body.end {
            output.push(',');
        }
        start = end + 1;
    }
    if babel {
        output.push(']');
        output.push_str(newline);
        output.push_str(&continuation);
    } else {
        output.push_str(newline);
        output.push_str(base);
        output.push('}');
    }
    Some(output)
}
