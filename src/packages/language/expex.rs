//! `ExPex`'s default wrap-style gloss layers, delimited by literal `//`.
//!
//! expex.tex defines gla with `#1//`, and glb/glc with `#1// `; their words
//! are read with space-delimited arguments. Word spacing and braced literal
//! words stay intact. Diacritics (+, @, brackets),
//! row options, custom layers, macros and alternative gloss styles stay opaque.

use crate::edit_plan::RuleEdits;
use crate::parse_context::ParseContext;
use crate::source_model::RuleOrigin;
use crate::{CompiledConfig, FormatError, syntax};
use std::ops::Range;

struct Row {
    command: Range<usize>,
    words: Vec<Range<usize>>,
    end: usize,
}

fn spaces(source: &str, cursor: &mut usize) -> Option<()> {
    let start = *cursor;
    while source
        .as_bytes()
        .get(*cursor)
        .is_some_and(u8::is_ascii_whitespace)
    {
        *cursor += 1;
    }
    // Empty paragraphs can be significant to these readers.
    (source[start..*cursor]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count()
        <= 1)
        .then_some(())
}

fn literal_word(text: &str) -> bool {
    text.chars()
        .all(|ch| ch.is_alphanumeric() || " \t{},.-'\":;!?()/=".contains(ch))
}

fn row(source: &str, cursor: &mut usize, name: &str) -> Option<Row> {
    let start = *cursor;
    let (found, end) = syntax::command_at(source, start)?;
    if found != name || !source.as_bytes().get(end)?.is_ascii_whitespace() {
        return None;
    }
    *cursor = end;
    spaces(source, cursor)?;
    let mut words = Vec::new();
    loop {
        if source[*cursor..].starts_with("//") {
            *cursor += 2;
            // Unlike gla, the lower-row macro includes a space in its delimiter.
            if name != "gla" && !source.as_bytes().get(*cursor)?.is_ascii_whitespace() {
                return None;
            }
            return (!words.is_empty()).then_some(Row {
                command: start..end,
                words,
                end: *cursor,
            });
        }
        let start = *cursor;
        if source.as_bytes().get(start) == Some(&b'{') {
            *cursor = syntax::literal_group_end(source, start)?;
            if !literal_word(&source[start + 1..*cursor - 1]) {
                return None;
            }
        } else {
            while let Some(ch) = source[*cursor..].chars().next() {
                if ch.is_ascii_whitespace() || source[*cursor..].starts_with("//") {
                    break;
                }
                // Unbraced gloss diacritics and active/special TeX tokens do not
                // qualify as literal words, even when column counts happen to match.
                if !ch.is_alphanumeric() && !".-'\":;!?()/=,".contains(ch) {
                    return None;
                }
                *cursor += ch.len_utf8();
            }
        }
        if *cursor == start {
            return None;
        }
        words.push(start..*cursor);
        if !source[*cursor..].starts_with("//")
            && !source.as_bytes().get(*cursor)?.is_ascii_whitespace()
        {
            return None;
        }
        spaces(source, cursor)?;
    }
}

fn translation_end(source: &str, mut cursor: usize) -> Option<usize> {
    while cursor < source.len() {
        if source[cursor..].starts_with("//") {
            return Some(cursor + 2);
        }
        match source.as_bytes()[cursor] {
            b'{' => cursor = syntax::literal_group_end(source, cursor)?,
            b'\\' => cursor = syntax::command_at(source, cursor)?.1,
            b'%' | b'^' | b'}' => return None,
            _ => cursor += source[cursor..].chars().next()?.len_utf8(),
        }
    }
    None
}

fn block(source: &str, header: usize) -> Option<(Vec<Row>, Option<Range<usize>>, usize)> {
    let mut cursor = header;
    spaces(source, &mut cursor)?;
    let mut rows = vec![row(source, &mut cursor, "gla")?];
    for name in ["glb", "glc"] {
        spaces(source, &mut cursor)?;
        if syntax::command_at(source, cursor).is_some_and(|(found, _)| found == name) {
            rows.push(row(source, &mut cursor, name)?);
        }
    }
    spaces(source, &mut cursor)?;
    let translation = if let Some(("glft", end)) = syntax::command_at(source, cursor) {
        let start = cursor;
        cursor = translation_end(source, end)?;
        spaces(source, &mut cursor)?;
        Some(
            start
                ..source[..cursor]
                    .trim_end_matches([' ', '\t', '\n', '\r'])
                    .len(),
        )
    } else {
        None
    };
    let ("endgl", _) = syntax::command_at(source, cursor)? else {
        return None;
    };
    (rows.len() >= 2
        && rows
            .iter()
            .all(|row| row.words.len() == rows[0].words.len()))
    .then_some((rows, translation, cursor))
}

#[expect(
    clippy::too_many_lines,
    reason = "The gloss scanner keeps layer boundaries, word spans, and their alignment edits in one source-order pass."
)]
pub fn format(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<RuleEdits, FormatError> {
    let mut edits = RuleEdits::default();
    if !config.config.alignment.enabled
        || source.contains("glstyle")
        || source.contains("defineglwlevels")
        || source.contains("everygl")
        || !config.config.syntax.entry_short_verbs.is_empty()
        || config
            .config
            .syntax
            .special
            .iter()
            .any(|rule| rule.verbatim)
    {
        return Ok(edits);
    }
    let parsed = parsing.snapshot(source, false, false)?;
    let analysis = parsed.analysis(&config.config);
    if analysis.has_translation_risk() {
        return Ok(edits);
    }
    let names = ["ex", "xe", "begingl", "endgl", "gla", "glb", "glc", "glft"];
    if names.iter().any(|name| {
        analysis.declared_commands().contains(*name)
            || config.config.syntax.commands.contains_key(*name)
            || config
                .config
                .protect
                .commands
                .iter()
                .any(|command| command == name)
            || config.config.breaks.rules.contains_key(*name)
    }) {
        return Ok(edits);
    }
    for token in analysis.model().tokens() {
        let Some(("begingl", header)) = token.control(source) else {
            continue;
        };
        let at = token.span.start;
        if !analysis
            .model()
            .invocation_context_at(at)
            .has_package("expex")
            || analysis
                .model()
                .invocation_rule(at)
                .is_some_and(|rule| rule.origin != RuleOrigin::Builtin)
            || analysis
                .model()
                .conditionals()
                .iter()
                .any(|branch| branch.span.contains(&at))
            || syntax::overlaps(&(at..header), &parsed.protected)
        {
            continue;
        }
        let Some((rows, translation, end)) = block(source, header) else {
            continue;
        };
        let range = header..end;
        edits.reads.push(at..end);
        if syntax::overlaps(&range, &parsed.protected) {
            continue;
        }
        let prefix = &source[syntax::line_start(source, at)..at];
        let base_indent = &prefix[..prefix.len() - prefix.trim_start_matches([' ', '\t']).len()];
        let newline = if source[at..end].contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        let mut seam_edits = Vec::new();
        let tokens = analysis.model().tokens();
        if let Some(previous) = tokens
            .iter()
            .rfind(|candidate| candidate.span.end <= at)
            .filter(|candidate| {
                source[candidate.span.end..at]
                    .trim_matches([' ', '\t', '\r', '\n'])
                    .is_empty()
                    && syntax::command_at(source, candidate.span.start)
                        .is_some_and(|(name, _)| name == "ex")
            })
        {
            let before_ex = syntax::line_start(source, previous.span.start);
            if source[before_ex..previous.span.start]
                .trim_matches([' ', '\t'])
                .is_empty()
            {
                seam_edits.push((previous.span.end..at, format!("{newline}{base_indent}")));
            }
        }
        if let Some(("endgl", endgl_end)) = syntax::command_at(source, end)
            && let Some(next) = tokens
                .iter()
                .find(|candidate| candidate.span.start >= endgl_end)
                .filter(|candidate| {
                    source[endgl_end..candidate.span.start]
                        .trim_matches([' ', '\t', '\r', '\n'])
                        .is_empty()
                        && syntax::command_at(source, candidate.span.start)
                            .is_some_and(|(name, _)| name == "xe")
                })
        {
            seam_edits.push((
                endgl_end..next.span.start,
                format!("{newline}{base_indent}"),
            ));
        }
        if !prefix.trim_matches([' ', '\t']).is_empty()
            && prefix.trim_matches([' ', '\t']) != r"\ex"
        {
            continue;
        }
        let base = base_indent;
        if !config.config.breaks.enabled
            && (rows.iter().any(|row| {
                !source[syntax::line_start(source, row.command.start)..row.command.start]
                    .trim()
                    .is_empty()
            }) || !source[syntax::line_start(source, end)..end]
                .trim()
                .is_empty())
        {
            continue;
        }
        for (range, text) in seam_edits {
            edits.edits.replace(range, text);
        }
        let row_indent = format!(
            "{base}{}",
            config.config.indent.unit("environment", "begingl")
        );
        let mut output = String::new();
        for row in &rows {
            output.push_str(newline);
            output.push_str(&row_indent);
            output.push_str(&source[row.command.start..row.end]);
        }
        if let Some(translation) = translation {
            output.push_str(newline);
            output.push_str(&row_indent);
            output.push_str(&source[translation]);
        }
        output.push_str(newline);
        output.push_str(base);
        if output != source[range.clone()] {
            edits.edits.replace(range, output);
        }
    }
    Ok(edits)
}
