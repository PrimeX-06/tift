//! Break standalone LNCS institute lists and epigraph quote/source pairs.

use super::{SourceToken, SourceTokenKind, column};
use crate::edit_plan::EditPlan;
use crate::parse_context::ParseContext;
use crate::source_model::RuleOrigin;
use crate::{CompiledConfig, FormatError, syntax};
use std::{borrow::Cow, ops::Range};

pub(super) fn is_active(source: &str, config: &CompiledConfig) -> bool {
    config.config.arguments.mode != crate::argument_layout::ArgumentsMode::Preserve
        && (config.config.arguments.mode == crate::argument_layout::ArgumentsMode::Expand
            || matches!(
                config.config.wrap.mode,
                crate::wrap::WrapMode::Wrap
                    | crate::wrap::WrapMode::Stable
                    | crate::wrap::WrapMode::Rewrap
            ))
        && (source.contains(r"\institute") || source.contains(r"\epigraph"))
        && !source.contains("^^")
}

#[expect(
    clippy::too_many_lines,
    reason = "The guarded institute and epigraph rewrite is one cohesive edit pass."
)]
pub(super) fn format<'s>(
    source: &'s str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<Cow<'s, str>, FormatError> {
    let parsed = parsing.snapshot(source, false, false)?;
    let analysis = parsed.analysis(&config.config);
    let model = analysis.model();
    let tokens = model.tokens();
    let overridden = |name: &str| {
        analysis.declared_commands().contains(name)
            || config.config.syntax.commands.contains_key(name)
            || config.config.protect.commands.iter().any(|key| key == name)
            || config.config.arguments.rules.contains_key(name)
    };
    let mut edits = EditPlan::new();
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate() {
        match token.kind {
            SourceTokenKind::OpenGroup => depth += 1,
            SourceTokenKind::CloseGroup => depth = depth.saturating_sub(1),
            _ => (),
        }
        let Some((name @ ("epigraph" | "institute"), end)) = token.control(source) else {
            continue;
        };
        let at = token.span.start;
        let institute = name == "institute";
        let package = if institute { "llncs" } else { "epigraph" };
        if depth != 0
            || overridden(name)
            || institute && (model.document_class() != Some(package) || overridden("and"))
            || !model.invocation_context_at(at).has_package(package)
            || model
                .invocation_rule(at)
                .is_some_and(|r| r.origin != RuleOrigin::Builtin)
        {
            continue;
        }
        let base = &source[syntax::line_start(source, at)..at];
        if !base.trim_matches([' ', '\t']).is_empty() {
            continue;
        }
        let signature = if institute { &b"g"[..] } else { &b"gg"[..] };
        let groups = crate::layout::signature_argument_ranges(
            source,
            end..source.len(),
            signature.iter().copied(),
        );
        let Some(last) = groups.last().filter(|_| groups.len() == signature.len()) else {
            continue;
        };
        let call = at..last.end;
        let tail = &source[last.end..syntax::line_end(source, last.end)];
        if !tail.trim().is_empty() && !tail.trim_start().starts_with('%')
            || source[call.clone()].contains('%')
            || source[end..groups[0].start].contains(['\r', '\n'])
            || syntax::overlaps(&call, &parsed.protected)
            || model
                .conditionals()
                .iter()
                .any(|c| c.span.start < call.end && call.start < c.span.end)
        {
            continue;
        }
        let multiline = source[call.clone()].contains('\n');
        let first = &groups[0];
        let gaps = if institute {
            if multiline {
                continue;
            }
            institute_gaps(source, first, &tokens[index + 1..])
        } else {
            let gap = first.end..last.start;
            if groups
                .iter()
                .any(|g| source[g.clone()].contains(['\n', '\r']))
                || !source[gap.clone()]
                    .trim_matches([' ', '\t', '\r', '\n'])
                    .is_empty()
                || source[gap.clone()].bytes().filter(|&b| b == b'\n').count() > 1
            {
                continue;
            }
            vec![gap]
        };
        let indent = &config.config.indent;
        if gaps.is_empty()
            || (!multiline
                && config.config.arguments.mode != crate::argument_layout::ArgumentsMode::Expand
                && column(&source[at - base.len()..last.end], indent.width)
                    <= config.config.wrap.columns)
        {
            continue;
        }
        let prefix = format!("{base}{}", indent.unit("mandatory-argument", "argument"));
        if indent
            .maximum
            .is_some_and(|max| column(&prefix, indent.width) > max)
        {
            continue;
        }
        let newline = if source.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        let continuation = format!("{newline}{prefix}");
        for gap in gaps {
            if source[gap.clone()] != continuation {
                edits.replace(gap, continuation.clone());
            }
        }
    }
    edits.apply_borrowing(source)
}

fn institute_gaps(source: &str, group: &Range<usize>, tokens: &[SourceToken]) -> Vec<Range<usize>> {
    let mut depth = 0usize;
    let mut gaps = Vec::new();
    for (i, token) in tokens
        .iter()
        .take_while(|t| t.span.start < group.end)
        .enumerate()
    {
        match token.kind {
            SourceTokenKind::OpenGroup => depth += 1,
            SourceTokenKind::CloseGroup => depth -= 1,
            SourceTokenKind::Control
                if depth == 1 && token.control(source).is_some_and(|(name, _)| name == "and") =>
            {
                if let Some(space) = i
                    .checked_sub(1)
                    .map(|p| &tokens[p])
                    .filter(|t| t.kind == SourceTokenKind::Space)
                {
                    gaps.push(space.span.clone());
                }
            }
            SourceTokenKind::Text if depth == 1 && source[token.span.clone()].contains('$') => {
                return Vec::new();
            }
            SourceTokenKind::Control
                if depth == 1
                    && matches!(&source[token.span.clone()], r"\(" | r"\[" | r"\begin") =>
            {
                return Vec::new();
            }
            _ => (),
        }
    }
    gaps
}
