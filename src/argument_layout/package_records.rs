//! Layout for standalone package records with literal delimiters.
use crate::edit_plan::EditPlan;
use crate::lexical_index::SourceTokenKind;
use crate::parse_context::ParseContext;
use crate::{CompiledConfig, FormatError, syntax};
use std::{borrow::Cow, ops::Range};

const COMMANDS: &[(&str, &str)] = &[
    ("DeclareGraphicsExtensions", "graphicx"),
    ("ex", "linguex"),
    ("addplot", "pgfplots"),
    ("DeclareAcronym", "acro"),
    ("ifstrequal", "etoolbox"),
    ("captionsetup", "subcaption"),
    ("index", "makeidx"),
    ("columnbreak", "multicol"),
    ("makenomenclature", "nomencl"),
    ("definecolorset", "xcolor"),
];

pub(super) fn active(source: &str, config: &CompiledConfig) -> bool {
    config.config.breaks.enabled
        && source.match_indices('\\').any(|(at, _)| {
            syntax::command_at(source, at)
                .is_some_and(|(name, _)| COMMANDS.iter().any(|(n, _)| *n == name))
        })
}

fn group(s: &str, at: usize) -> Option<Range<usize>> {
    (s.as_bytes().get(at) == Some(&b'{'))
        .then(|| syntax::balanced_end(s, at, b'{', b'}'))
        .flatten()
        .map(|end| at..end)
}
fn content<'s>(s: &'s str, g: &Range<usize>) -> &'s str {
    &s[g.start + 1..g.end - 1]
}
fn plain(s: &str) -> bool {
    !s.contains(['\\', '%', '#', '^', '~', '&'])
}
fn hspace(s: &str) -> usize {
    s.len() - s.trim_start_matches([' ', '\t']).len()
}

pub(super) fn format<'s>(
    s: &'s str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<Cow<'s, str>, FormatError> {
    format_package_records(s, config, parsing)
}

fn format_package_records<'s>(
    s: &'s str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<Cow<'s, str>, FormatError> {
    let parsed = parsing.snapshot(s, true, true)?;
    let analysis = parsed.analysis(&config.config);
    let model = analysis.model();
    if s.contains("^^")
        || !config.config.syntax.entry_short_verbs.is_empty()
        || config
            .config
            .syntax
            .special
            .iter()
            .any(|rule| rule.verbatim)
    {
        return Ok(Cow::Borrowed(s));
    }
    let mut edits = EditPlan::new();
    let mut depth = 0usize;
    let blocked = |name: &str, at: usize| {
        analysis.declared_commands().contains(name)
            || config.config.arguments.rules.contains_key(name)
            || config.config.breaks.rules.contains_key(name)
            || config.config.syntax.commands.contains_key(name)
            || config.config.protect.commands.iter().any(|n| n == name)
            || syntax::is_protected(at, &parsed.protected)
            || model
                .invocation_rule(at)
                .is_some_and(|r| r.origin != crate::source_model::RuleOrigin::Builtin)
            || model.conditionals().iter().any(|c| c.span.contains(&at))
    };
    for token in model.tokens() {
        match token.kind {
            SourceTokenKind::OpenGroup => depth += 1,
            SourceTokenKind::CloseGroup => depth = depth.saturating_sub(1),
            _ => (),
        }
        let Some((name, end)) = token.control(s) else {
            continue;
        };
        let Some(&(_, pkg)) = COMMANDS.iter().find(|(n, _)| *n == name) else {
            continue;
        };
        let at = token.span.start;
        let context = model.invocation_context_at(at);
        let env = context.environment();
        if depth != 0
            || blocked(name, at)
            || !context.has_package(pkg)
            || env.is_some_and(|e| {
                analysis.declared_environments().contains(e)
                    || config.config.syntax.environment_arguments.contains_key(e)
            })
        {
            continue;
        }
        let line = &s[syntax::line_start(s, at)..syntax::line_end(s, end)];
        let prefix = &s[syntax::line_start(s, at)..at];
        let base = &prefix[..hspace(prefix)];
        let nl = if line.ends_with("\r\n") { "\r\n" } else { "\n" };
        let unit = config.config.indent.unit("mandatory-argument", "argument");
        let inner = format!("{base}{unit}");
        let wide = matches!(
            config.config.wrap.mode,
            crate::wrap::WrapMode::Wrap
                | crate::wrap::WrapMode::Rewrap
                | crate::wrap::WrapMode::Stable
        ) && super::column(
            line.trim_end_matches(['\r', '\n']),
            config.config.indent.width,
        ) > config.config.wrap.columns;
        if line.contains('%') || (name != "columnbreak" && prefix != base) {
            continue;
        }
        let mut record = |span: Range<usize>, text: String| {
            if s[span.clone()] != text {
                edits.replace(span, text);
            }
        };
        format_record_command(
            s,
            config,
            (name, env, wide, at, end),
            (&inner, base, nl),
            &blocked,
            &mut record,
        );
    }
    edits.resolve_first_wins().apply_borrowing(s)
}

fn format_record_command(
    s: &str,
    config: &CompiledConfig,
    (name, env, wide, at, end): (&str, Option<&str>, bool, usize, usize),
    (inner, base, nl): (&str, &str, &str),
    blocked: &impl Fn(&str, usize) -> bool,
    record: &mut impl FnMut(Range<usize>, String),
) {
    let rest = &s[end..];
    let only_tail = |end| s[end..syntax::line_end(s, end)].trim().is_empty();
    match name {
        "columnbreak" if matches!(env, Some("multicols" | "multicols*")) => {
            let mut p = end;
            if rest.starts_with('[') {
                let Some(close) = rest.find(']') else { return };
                if !matches!(&rest[1..close], "0" | "1" | "2" | "3" | "4") {
                    return;
                }
                p += close + 1;
            }
            let next = p + hspace(&s[p..]);
            if s[next..].chars().next().is_some_and(char::is_alphabetic) {
                let seam = if p != end && p == next { "%" } else { "" };
                record(p..next, format!("{seam}{nl}{base}"));
            }
        }
        "makenomenclature" if env.is_none() => {
            let next = end + hspace(rest);
            if let Some(("nomenclature", mut p)) = syntax::command_at(s, next)
                && !blocked("nomenclature", next)
            {
                if s[p..].starts_with('[') {
                    let Some(close) = syntax::balanced_end(s, p, b'[', b']') else {
                        return;
                    };
                    p = close;
                }
                if group(s, p)
                    .and_then(|g| group(s, g.end))
                    .is_some_and(|g| only_tail(g.end))
                {
                    record(end..next, format!("{nl}{base}"));
                }
            }
        }
        "index" if wide && matches!(env, None | Some("document")) => {
            if let Some((cuts, finish)) = parse_index_chain(s, end, blocked)
                && only_tail(finish)
            {
                for gap in cuts {
                    let seam = if gap.is_empty() { "%" } else { "" };
                    record(gap, format!("{seam}{nl}{base}"));
                }
            }
        }
        "ex" if matches!(env, None | Some("document")) && rest.starts_with('.') => {
            format_ex_rows(s, at, inner, blocked, record);
        }
        _ if config.config.arguments.mode == crate::argument_layout::ArgumentsMode::Preserve => (),
        "DeclareGraphicsExtensions" => format_graphics_extensions(s, end, only_tail, record),
        "ifstrequal" if wide => format_ifstrequal(s, at, end, inner, nl, only_tail, record),
        "captionsetup" | "DeclareAcronym" if config.config.arguments.split_commas => {
            let p = if name == "captionsetup" {
                if !rest.starts_with("[subfigure]") {
                    return;
                }
                end + 11
            } else {
                let Some(id) = group(s, end) else { return };
                id.end
            };
            if let Some(g) = group(s, p)
                && only_tail(g.end)
            {
                let body = content(s, &g);
                if ((name == "captionsetup" && wide) || body.contains('\n'))
                    && let Some(new) = fields(
                        body,
                        inner,
                        base,
                        nl,
                        config.config.arguments.align_equals,
                        name,
                    )
                {
                    record(g.start + 1..g.end - 1, new);
                }
            }
        }
        "addplot" if env == Some("axis") => {
            let p = end + hspace(rest);
            let Some(after) = s[p..].strip_prefix("coordinates") else {
                return;
            };
            let q = s.len() - after.len() + hspace(after);
            if let Some(g) = group(s, q)
                && s[g.end..syntax::line_end(s, g.end)].trim() == ";"
                && (wide || content(s, &g).contains('\n'))
                && let Some(new) = points(content(s, &g), inner, base, nl)
            {
                record(g.start + 1..g.end - 1, new);
            }
        }
        "definecolorset" if wide => format_color_set(s, end, inner, nl, record),
        _ => (),
    }
}

fn format_color_set(
    source: &str,
    end: usize,
    inner: &str,
    newline: &str,
    record: &mut impl FnMut(Range<usize>, String),
) {
    let mut position = end;
    let mut arguments = Vec::new();
    for _ in 0..4 {
        let Some(argument) = group(source, position) else {
            break;
        };
        position = argument.end;
        arguments.push(argument);
    }
    if let [model, _, _, group] = arguments.as_slice()
        && source[position..syntax::line_end(source, position)]
            .trim()
            .is_empty()
        && matches!(
            content(source, model),
            "rgb" | "RGB" | "gray" | "cmyk" | "HTML"
        )
        && plain(&source[end..position])
    {
        let parts: Vec<_> = content(source, group).split(';').collect();
        if parts.len() > 1
            && parts.iter().all(|part| {
                part.contains(',')
                    && part
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b" ,.+-".contains(&byte))
            })
        {
            let mut replacement = parts[0].to_owned();
            for part in &parts[1..] {
                replacement.push(';');
                if !part.starts_with(' ') {
                    replacement.push('%');
                }
                replacement.push_str(newline);
                replacement.push_str(inner);
                replacement.push_str(part.trim_start_matches(' '));
            }
            record(group.start + 1..group.end - 1, replacement);
        }
    }
}

fn format_ex_rows(
    source: &str,
    at: usize,
    inner: &str,
    blocked: &impl Fn(&str, usize) -> bool,
    record: &mut impl FnMut(Range<usize>, String),
) {
    let mut start = syntax::line_end(source, at);
    for child in ["a", "b", "c", "d", "e", "f"] {
        let row = &source[start..syntax::line_end(source, start)];
        let p = start + hspace(row);
        let marker = format!(r"\{child}.");
        if !source[p..].starts_with(&marker)
            || blocked(child, p)
            || !plain(&source[p + marker.len()..start + row.len()])
        {
            break;
        }
        record(start..p, inner.to_owned());
        start += row.len();
    }
}

fn format_graphics_extensions(
    source: &str,
    end: usize,
    only_tail: impl Fn(usize) -> bool,
    record: &mut impl FnMut(Range<usize>, String),
) {
    if let Some(g) = group(source, end)
        && only_tail(g.end)
    {
        let parts: Vec<_> = content(source, &g)
            .split(',')
            .map(|x| x.trim_matches([' ', '\t']))
            .collect();
        if parts.len() > 1
            && parts.iter().all(|p| {
                p.strip_prefix('.')
                    .is_some_and(|x| !x.is_empty() && x.bytes().all(|c| c.is_ascii_alphanumeric()))
            })
        {
            record(g.start + 1..g.end - 1, parts.join(","));
        }
    }
}

fn format_ifstrequal(
    source: &str,
    at: usize,
    end: usize,
    inner: &str,
    nl: &str,
    only_tail: impl Fn(usize) -> bool,
    record: &mut impl FnMut(Range<usize>, String),
) {
    let mut p = end;
    let mut groups = Vec::new();
    for _ in 0..4 {
        p += hspace(&source[p..]);
        let Some(g) = group(source, p) else { break };
        p = g.end;
        groups.push(g);
    }
    if let [_, b, c, d] = groups.as_slice()
        && only_tail(p)
        && !source[at..p].contains(['\n', '%', '#', '^'])
    {
        for gap in [b.end..c.start, c.end..d.start] {
            record(gap, format!("{nl}{inner}"));
        }
    }
}

fn parse_index_chain(
    source: &str,
    end: usize,
    blocked: &impl Fn(&str, usize) -> bool,
) -> Option<(Vec<Range<usize>>, usize)> {
    let mut position = end;
    let mut cuts = Vec::new();
    while let Some(key) = group(source, position) {
        if !plain(content(source, &key)) || source[key.clone()].contains('\n') {
            break;
        }
        position = key.end;
        let next = position + hspace(&source[position..]);
        if let Some(("index", finish)) = syntax::command_at(source, next)
            && !blocked("index", next)
        {
            cuts.push(position..next);
            position = finish;
        } else {
            break;
        }
    }
    (!cuts.is_empty()).then_some((cuts, position))
}

fn fields(
    body: &str,
    inner: &str,
    base: &str,
    nl: &str,
    align: bool,
    name: &str,
) -> Option<String> {
    if !plain(body)
        || body
            .lines()
            .skip(1)
            .any(|l| l.trim().is_empty() && !l.is_empty() && l != base)
    {
        return None;
    }
    let entries = crate::alignment::comma_parts(body)?;
    let mut fields = Vec::new();
    for entry in entries {
        let (k, v) = entry.trim().split_once('=')?;
        let k = k.trim_end();
        let v = v.trim_start();
        if !matches!(
            (name, k),
            (
                "DeclareAcronym",
                "short"
                    | "long"
                    | "short-plural"
                    | "long-plural"
                    | "class"
                    | "tag"
                    | "sort"
                    | "description"
                    | "plural"
            ) | (
                "captionsetup",
                "font"
                    | "labelfont"
                    | "textfont"
                    | "justification"
                    | "singlelinecheck"
                    | "labelformat"
                    | "labelsep"
                    | "position"
                    | "skip"
                    | "margin"
                    | "width"
                    | "format"
                    | "list"
                    | "hypcap"
            )
        ) || v.is_empty()
            || v.contains(['\r', '\n'])
        {
            return None;
        }
        fields.push((k, v));
    }
    if fields.len() < 2 {
        return None;
    }
    let width = fields.iter().map(|(k, _)| k.len()).max()?;
    let mut rows = Vec::new();
    for (k, v) in fields {
        let pad = if align { width - k.len() + 1 } else { 1 };
        rows.push(format!("{nl}{inner}{k}{}= {v}", " ".repeat(pad)));
    }
    Some(format!("{}{nl}{base}", rows.join(",")))
}
fn points(body: &str, inner: &str, base: &str, nl: &str) -> Option<String> {
    let mut rest = body;
    let mut out = String::new();
    let mut count = 0;
    while !rest.trim_start_matches([' ', '\t', '\r', '\n']).is_empty() {
        let point = rest.trim_start_matches([' ', '\t', '\r', '\n']);
        let gap = &rest[..rest.len() - point.len()];
        if count > 0 {
            for _ in 1..gap.bytes().filter(|&b| b == b'\n').count() {
                out.push_str(nl);
            }
        }
        let data = point.strip_prefix('(')?;
        let close = data.find(')')?;
        let (x, y) = data[..close].split_once(',')?;
        let coordinates: [&str; 2] = (x, y).into();
        if !coordinates
            .iter()
            .all(|n| n.trim().parse::<f64>().is_ok_and(f64::is_finite))
        {
            return None;
        }
        out.push_str(nl);
        out.push_str(inner);
        out.push_str(&point[..close + 2]);
        rest = &data[close + 1..];
        count += 1;
    }
    (count >= 2).then(|| format!("{out}{nl}{base}"))
}
