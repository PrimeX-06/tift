//! Align exam choice text and full names in `acronym` entries.
use crate::edit_plan::EditPlan;
use crate::lexical_index::SourceTokenKind;
use crate::parse_context::ParseContext;
use crate::source_model::RuleOrigin;
use crate::{CompiledConfig, FormatError, syntax, trivia};
use std::{borrow::Cow, ops::Range};

pub(super) fn active(source: &str, config: &CompiledConfig) -> bool {
    config.config.arguments.mode != crate::argument_layout::ArgumentsMode::Preserve
        && (source.contains(r"\begin{choices}") || source.contains(r"\acro"))
        && !source.contains("^^")
}

pub(super) fn format<'s>(
    source: &'s str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<Cow<'s, str>, FormatError> {
    let parsed = parsing.snapshot(source, false, false)?;
    let analysis = parsed.analysis(&config.config);
    let model = analysis.model();
    let mut edits = EditPlan::new();
    let mut depth = 0usize;
    let mut acronym_rows = Vec::<AcronymRow>::new();
    let mut choice_rows = Vec::<ChoiceRow>::new();
    let acronym_context = AcronymContext {
        source,
        model,
        config,
        declared_commands: analysis.declared_commands(),
        protected: &parsed.protected,
    };

    for token in model.tokens() {
        match token.kind {
            SourceTokenKind::OpenGroup => depth += 1,
            SourceTokenKind::CloseGroup => depth = depth.saturating_sub(1),
            _ => (),
        }
        if depth != 0 || syntax::is_protected(token.span.start, &parsed.protected) {
            continue;
        }
        let Some((name, end)) = token.control(source) else {
            continue;
        };
        let at = token.span.start;
        let context = model.invocation_context_at(at);
        let Some(environment) = context.environment() else {
            continue;
        };
        if analysis.declared_environments().contains(environment)
            || config
                .config
                .syntax
                .environment_arguments
                .contains_key(environment)
            || model
                .conditionals()
                .iter()
                .any(|conditional| conditional.span.contains(&at))
        {
            continue;
        }

        if environment == "choices"
            && matches!(name, "choice" | "CorrectChoice" | "correctchoice")
            && !config
                .config
                .protect
                .commands
                .iter()
                .any(|command| command == name)
            && !config.config.arguments.rules.contains_key(name)
            && !config.config.syntax.commands.contains_key(name)
        {
            let line_start = syntax::line_start(source, at);
            let line_end = syntax::line_end(source, at);
            let body = trivia::skip(source, end);
            let line = &source[line_start..line_end];
            if body < line_end
                && !line.contains('%')
                && !syntax::overlaps(&(body..line_end), &parsed.protected)
                && model
                    .invocation_context_at(body)
                    .environment()
                    .is_none_or(|env| env == "choices")
                && !source[body..line_end].trim().is_empty()
            {
                choice_rows.push(ChoiceRow {
                    at,
                    marker_end: syntax::command_at(source, at)
                        .map_or(end, |(_, marker_end)| marker_end),
                    end: line_end,
                    body,
                    line_start,
                    aligned_body_column: 0,
                });
            }
        }

        if let Some(row) = acronym_row(&acronym_context, name, end, at) {
            acronym_rows.push(row);
        }
    }

    align_acronym_runs(source, &acronym_rows, config, &mut edits);
    align_choice_continuations(source, &mut choice_rows, model, config, &mut edits);
    // Acronym spacing, option spacing, and continuation indents are collected separately, then sorted by source position before merging.
    edits.apply_borrowing_recorded(source, None)
}

struct AcronymContext<'a> {
    source: &'a str,
    model: &'a crate::source_model::SourceModel,
    config: &'a CompiledConfig,
    declared_commands: &'a std::collections::HashSet<String>,
    protected: &'a [Range<usize>],
}

fn acronym_row(
    context: &AcronymContext<'_>,
    name: &str,
    end: usize,
    at: usize,
) -> Option<AcronymRow> {
    let source = context.source;
    let model = context.model;
    let config = context.config;
    let invocation = model.invocation_context_at(at);
    if name != "acro"
        || !invocation.has_package("acronym")
        || context.declared_commands.contains(name)
        || config.config.syntax.commands.contains_key(name)
        || config.config.arguments.rules.contains_key(name)
        || config
            .config
            .protect
            .commands
            .iter()
            .any(|command| command == name)
        || model
            .invocation_rule(at)
            .is_some_and(|rule| rule.origin != RuleOrigin::Builtin)
    {
        return None;
    }
    let signature = crate::packages::command_signature_in_context(source, name, end, &invocation)?;
    let groups =
        crate::layout::signature_argument_ranges(source, end..source.len(), signature.bytes());
    let (short, full) = (groups.first()?, groups.last()?);
    if groups.len() < 2
        || source.as_bytes().get(short.start) != Some(&b'{')
        || source.as_bytes().get(full.start) != Some(&b'{')
        || groups[groups.len() - 2].end > full.start
        || source[short.clone()].contains(['%', '\n', '\r'])
        || source[full.clone()].contains(['%', '\n', '\r'])
        || source[at..full.end].contains(['\n', '\r'])
        || syntax::overlaps(&(short.start..full.end), context.protected)
    {
        return None;
    }
    let label = &source[short.start + 1..short.end - 1];
    let gap_start = groups[groups.len() - 2].end;
    let gap = &source[gap_start..full.start];
    if label.trim().is_empty()
        || label.contains(['\\', '{', '}', '[', ']', '$'])
        || gap.is_empty()
        || !gap.chars().all(char::is_whitespace)
        || gap.contains(['\n', '\r'])
    {
        return None;
    }
    Some(AcronymRow {
        command: at..full.end,
        short: label.to_owned(),
        gap: gap_start..full.start,
    })
}

struct AcronymRow {
    command: Range<usize>,
    short: String,
    gap: Range<usize>,
}

fn align_acronym_runs(
    source: &str,
    rows: &[AcronymRow],
    config: &CompiledConfig,
    edits: &mut EditPlan<'static>,
) {
    let mut run_start = 0;
    while run_start < rows.len() {
        let mut run_end = run_start + 1;
        while run_end < rows.len() {
            let between = &source[rows[run_end - 1].command.end..rows[run_end].command.start];
            if between.contains('%')
                || between.bytes().filter(|byte| *byte == b'\n').count() > 1
                || !between.chars().all(char::is_whitespace)
            {
                break;
            }
            run_end += 1;
        }
        let run = &rows[run_start..run_end];
        if run.len() >= 2 {
            let target = run
                .iter()
                .map(|row| display_width(&row.short, config.config.indent.width))
                .max()
                .unwrap_or(0);
            for row in run {
                let width = display_width(&row.short, config.config.indent.width);
                let padding = target.saturating_sub(width) + 1;
                let line_start = syntax::line_start(source, row.command.start);
                let line_end = syntax::line_end(source, row.command.start);
                let current = display_width(
                    source[line_start..line_end].trim_end_matches(['\r', '\n']),
                    config.config.indent.width,
                );
                let old_gap = &source[row.gap.clone()];
                let new_width = current
                    .saturating_sub(display_width(old_gap, config.config.indent.width))
                    .saturating_add(padding);
                if new_width <= config.config.wrap.columns {
                    edits.replace(row.gap.clone(), " ".repeat(padding));
                }
            }
        }
        run_start = run_end;
    }
}

struct ChoiceRow {
    at: usize,
    marker_end: usize,
    end: usize,
    body: usize,
    line_start: usize,
    aligned_body_column: usize,
}

fn align_choice_continuations(
    source: &str,
    rows: &mut [ChoiceRow],
    model: &crate::source_model::SourceModel,
    config: &CompiledConfig,
    edits: &mut EditPlan<'static>,
) {
    let mut run_start = 0;
    while run_start < rows.len() {
        let mut run_end = run_start + 1;
        while run_end < rows.len() {
            let between = &source[rows[run_end - 1].end..rows[run_end].line_start];
            if between.contains('%')
                || between.contains("\\begin")
                || between.contains("\\end")
                || between.bytes().filter(|byte| *byte == b'\n').count() > 1
                || model.invocation_context_at(rows[run_end].at).environment() != Some("choices")
            {
                break;
            }
            run_end += 1;
        }
        align_choice_run(source, &mut rows[run_start..run_end], config, edits);
        run_start = run_end;
    }

    align_choice_continuation_lines(source, rows, model, config, edits);
}

fn align_choice_run(
    source: &str,
    rows: &mut [ChoiceRow],
    config: &CompiledConfig,
    edits: &mut EditPlan<'static>,
) {
    let marker_width = rows
        .iter()
        .map(|row| display_width(&source[row.at..row.marker_end], config.config.indent.width))
        .max()
        .unwrap_or(0);
    for row in rows {
        let marker = &source[row.at..row.marker_end];
        let marker_gap = &source[row.marker_end..row.body];
        if marker_gap.is_empty()
            || marker_gap.contains(['%', '\r', '\n'])
            || !marker_gap.chars().all(char::is_whitespace)
        {
            continue;
        }
        let desired =
            marker_width.saturating_sub(display_width(marker, config.config.indent.width)) + 1;
        let aligned_body_column =
            display_width(&source[row.line_start..row.at], config.config.indent.width)
                + marker_width
                + 1;
        let line = &source[row.line_start..row.end];
        let current_width = display_width(
            line.trim_end_matches(['\r', '\n']),
            config.config.indent.width,
        );
        let resulting_width = current_width
            .saturating_sub(display_width(marker_gap, config.config.indent.width))
            .saturating_add(desired);
        if resulting_width <= config.config.wrap.columns {
            if display_width(marker_gap, config.config.indent.width) < desired {
                row.aligned_body_column = aligned_body_column;
                edits.replace(row.marker_end..row.body, " ".repeat(desired));
            } else {
                row.aligned_body_column = display_width(
                    &source[row.line_start..row.body],
                    config.config.indent.width,
                );
            }
        } else {
            row.aligned_body_column = display_width(
                &source[row.line_start..row.body],
                config.config.indent.width,
            );
        }
    }
}

fn align_choice_continuation_lines(
    source: &str,
    rows: &[ChoiceRow],
    model: &crate::source_model::SourceModel,
    config: &CompiledConfig,
    edits: &mut EditPlan<'static>,
) {
    for row in rows {
        let marker_column = row.aligned_body_column;
        let mut cursor = if source[row.end..].starts_with("\r\n") {
            row.end + 2
        } else if source[row.end..].starts_with('\n') {
            row.end + 1
        } else {
            row.end
        };
        while cursor < source.len() {
            let end = syntax::line_end(source, cursor);
            let line = &source[cursor..end];
            if line.trim().is_empty()
                || line.trim_start().starts_with('%')
                || line.contains(r"\choice")
                || line.contains(r"\CorrectChoice")
                || line.contains(r"\correctchoice")
                || model.invocation_context_at(cursor).environment() != Some("choices")
            {
                break;
            }
            let leading = line.len() - line.trim_start_matches([' ', '\t']).len();
            if leading == 0 || line[..leading].contains('%') {
                break;
            }
            let current = display_width(&line[..leading], config.config.indent.width);
            if current < marker_column {
                let mut replacement = line[..leading].to_owned();
                replacement.push_str(&" ".repeat(marker_column - current));
                if display_width(&replacement, config.config.indent.width)
                    <= config.config.wrap.columns
                {
                    edits.replace(cursor..cursor + leading, replacement);
                }
            }
            cursor = if source[end..].starts_with("\r\n") {
                end + 2
            } else if end < source.len() {
                end + 1
            } else {
                end
            };
        }
    }
}

fn display_width(text: &str, tab: usize) -> usize {
    let mut column = 0;
    for character in text.chars() {
        if character == '\t' {
            column += tab - column % tab;
        } else {
            column += unicode_width::UnicodeWidthChar::width(character).unwrap_or(0);
        }
    }
    column
}
