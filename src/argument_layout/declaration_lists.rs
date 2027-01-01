//! Locate standalone declarations and reflow their literal list arguments.

mod bibliography_driver;
mod metadata;
mod package_options;
mod sourcemap;

use super::ForeachListMode;
use crate::edit_plan::EditPlan;
use crate::parse_context::ParseContext;
use crate::{CompiledConfig, FormatError, syntax};
use metadata::{Context, Declaration, Layout, Protection, Record};
use std::ops::Range;

pub(super) fn is_active(source: &str, config: &CompiledConfig) -> bool {
    let arguments = &config.config.arguments;
    arguments.mode != crate::argument_layout::ArgumentsMode::Preserve
        && (source.contains(r"\lstdefinelanguage")
            || arguments.split_commas
                && (source.contains(r"\bib{")
                    || source.contains(r"\bib ")
                    || source.contains(r"\lstdefinestyle") && source.contains("morekeywords"))
            || package_options::is_active(source, config)
            || source.contains(r"\newgeometry")
            || source.contains(r"\captionsetup")
            || source.contains(r"\lstset") && arguments.split_commas
            || source.contains(r"\pdfstringdefDisableCommands")
            || source.contains(r"\chemfig") && source.contains('\n')
            || source.contains("glossaryentry")
            || source.contains(r"\hyphenation")
            || source.contains(r"\DeclareFontShape")
            || source.contains(r"\affiliation")
            || source.contains(r"\address") && source.contains(r"\\")
            || source.contains(r"\DeclareCiteCommand")
            || source.contains(r"\DeclareSourcemap")
            || source.contains(r"\DeclareBibliographyDriver")
            || arguments.graphics_paths != ForeachListMode::Preserve
                && source.contains(r"\graphicspath")
            || arguments.listings_literate
                && source.contains("literate")
                && source.contains(r"\lst"))
}

pub(super) fn format<'s>(
    source: &'s str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<std::borrow::Cow<'s, str>, FormatError> {
    let parsed = parsing.snapshot(source, true, false)?;
    let analysis = parsed.analysis(&config.config);
    let declared = analysis.declared_commands();
    let options = &config.config.arguments;
    let mut edits = EditPlan::new();
    let mut consumed = 0;
    for token in parsed.commands() {
        if token.span.start < consumed {
            continue;
        }
        let raw_name = &source[token.span.start + 1..token.span.end];
        let Some(declaration) = metadata::declaration(raw_name, options) else {
            continue;
        };
        let name = declaration.name;
        if declared.contains(name)
            || config.config.syntax.commands.contains_key(name)
            || config.config.syntax.commands.contains_key(raw_name)
            || config
                .config
                .protect
                .commands
                .iter()
                .any(|command| command == name || command == raw_name)
            || name != "smartdiagramset"
                && (options.rules.contains_key(name) || options.rules.contains_key(raw_name))
        {
            continue;
        }
        let base = source[..token.span.start].rsplit('\n').next().unwrap_or("");
        if !base.trim_matches([' ', '\t']).is_empty() {
            continue;
        }
        let Some((argument_start, signature)) =
            declaration_header(source, token, raw_name, declaration, &analysis)
        else {
            continue;
        };
        let groups = crate::layout::signature_argument_ranges(
            source,
            argument_start..source.len(),
            signature.iter().copied(),
        );
        let call = DeclarationCall {
            declaration,
            token,
            base,
            groups: &groups,
            arity: signature.len(),
        };
        if let Some(end) = format_declaration(
            source,
            &call,
            &parsed.protected,
            &analysis,
            config,
            &mut edits,
        ) {
            consumed = end;
        }
    }
    edits.resolve_first_wins().apply_borrowing(source)
}

struct DeclarationCall<'a> {
    declaration: Declaration<'a>,
    token: &'a syntax::LayoutToken,
    base: &'a str,
    groups: &'a [Range<usize>],
    arity: usize,
}

fn format_declaration(
    source: &str,
    call: &DeclarationCall<'_>,
    protected: &[Range<usize>],
    analysis: &crate::source_analysis::SourceAnalysis<'_>,
    config: &CompiledConfig,
    edits: &mut EditPlan<'_>,
) -> Option<usize> {
    let DeclarationCall {
        declaration,
        token,
        base,
        groups,
        ..
    } = *call;
    let name = declaration.name;
    let settings = &config.config;
    let known = |package| {
        settings.arguments.split_commas
            && settings.breaks.enabled
            && !settings.breaks.rules.contains_key(name)
            && super::repeated::known_call(
                source,
                token.span.start,
                name,
                package,
                config,
                analysis,
                protected,
            )
    };
    if matches!(declaration.layout, Layout::Records(Record::Bib))
        && (!known("amsrefs")
            || groups.len() != 3
            || source[token.span.end..groups[2].start].contains(['%', '#', '\\', '^']))
    {
        return None;
    }
    let class_keywords = matches!(
        declaration.layout,
        Layout::ListingsSet | Layout::ListingsStyle | Layout::Records(Record::ListingsLanguage)
    ) && groups.last().is_some_and(|group| {
        let body = &source[group.clone()];
        body.contains("morekeywords") && body.contains('[') && !body.contains(['%', '#', '^'])
    }) && known("listings");
    if class_keywords
        && matches!(
            declaration.layout,
            Layout::ListingsSet | Layout::ListingsStyle
        )
    {
        let group = groups.last()?;
        let tail = source[group.end..].split('\n').next()?.trim();
        if (tail.is_empty() || tail.starts_with('%'))
            && groups.len() == if name == "lstset" { 1 } else { 2 }
            && groups
                .iter()
                .all(|span| source[span.clone()].starts_with('{'))
            && !source[token.span.end..group.start].contains(['%', '#', '\\', '^'])
        {
            super::declaration_records::listing_classes(
                source, group, base, protected, config, edits,
            );
        }
        return Some(group.end);
    }
    if matches!(declaration.layout, Layout::BibliographyDriver) {
        let (target, text) =
            bibliography_driver::format(source, token, groups, protected, analysis, config)?;
        let end = target.end;
        edits.replace(target, text);
        return Some(end);
    }
    if package_options::package(name).is_some()
        && let Some((target, text)) =
            package_options::format(source, token, groups, protected, analysis, config)
    {
        edits.replace(target, text);
        return Some(groups.last().expect("complete declaration").end);
    }
    if matches!(declaration.layout, Layout::PackageOptions) {
        return None;
    }
    format_editable_group(
        source,
        call,
        protected,
        analysis,
        config,
        edits,
        class_keywords,
    )
}

fn format_editable_group(
    source: &str,
    call: &DeclarationCall<'_>,
    protected: &[Range<usize>],
    analysis: &crate::source_analysis::SourceAnalysis<'_>,
    config: &CompiledConfig,
    edits: &mut EditPlan<'_>,
    class_keywords: bool,
) -> Option<usize> {
    let DeclarationCall {
        declaration,
        token,
        base,
        groups,
        ..
    } = *call;
    let name = declaration.name;
    let group =
        editable_declaration_group(source, declaration, token.span.start, groups, protected)?;
    match declaration.layout {
        Layout::Address => {
            if let Some(text) = letter_address(source, token, group, base, config, analysis) {
                edits.replace(group.clone(), text);
            }
        }
        Layout::Sourcemap => {
            if let Some(text) = sourcemap::format(source, token, base, group, analysis, config) {
                edits.replace(group.clone(), text);
            }
        }
        Layout::Authoring => super::declaration_records::authoring_breaks(
            source, token, base, groups, analysis, config, edits,
        ),
        Layout::Chemistry => {
            let body = group.start + 1..group.end - 1;
            if let Some(text) = format_chemfig(
                source,
                &body,
                base,
                groups.len() == 1,
                token.span.start,
                analysis,
                config,
            ) {
                edits.replace(body, text);
            }
        }
        _ => {
            let options = &config.config.arguments;
            let simple_listings = matches!(declaration.layout, Layout::ListingsSet)
                && options.split_commas
                && options.commands.iter().any(|command| command == name)
                && analysis
                    .model()
                    .invocation_context_at(token.span.start)
                    .has_package("listings");
            if matches!(declaration.layout, Layout::KeyList) || simple_listings {
                if let Some(text) = long_key_list(source, group, config, simple_listings) {
                    edits.replace(group.clone(), text);
                    return Some(group.end);
                }
                if !simple_listings {
                    return Some(group.end);
                }
            }
            render_declaration(source, config, call, class_keywords, edits);
        }
    }
    Some(group.end)
}

fn editable_declaration_group<'g>(
    source: &str,
    declaration: Declaration<'_>,
    at: usize,
    groups: &'g [Range<usize>],
    protected: &[Range<usize>],
) -> Option<&'g Range<usize>> {
    let group = groups.last()?;
    let glossary = matches!(declaration.protection, Protection::Glossary);
    let header = if glossary {
        at..groups.get(1)?.end
    } else {
        at..group.end
    };
    if !source[group.clone()].starts_with('{') || group.end - group.start < 2 {
        return None;
    }
    if syntax::overlaps(&header, protected) {
        let editable = match declaration.protection {
            Protection::BibFields => {
                super::command_rules::operand_protection(protected, groups, header)
            }
            Protection::Caption => protected
                .iter()
                .filter(|span| span.start < header.end && header.start < span.end)
                .all(|span| span.start == groups[0].start && span.end == group.end),
            Protection::Operands => protected
                .iter()
                .filter(|span| span.start < header.end && header.start < span.end)
                .all(|span| groups.contains(span)),
            Protection::Glossary => {
                super::declaration_records::glossary_data(&groups[..2], protected, &header)
            }
            Protection::Opaque => false,
        };
        if !editable {
            return None;
        }
    }
    let tail = source[group.end..].split('\n').next().unwrap_or("").trim();
    (tail.is_empty() || tail.starts_with('%')).then_some(group)
}

fn letter_address(
    source: &str,
    token: &syntax::LayoutToken,
    group: &Range<usize>,
    base: &str,
    config: &CompiledConfig,
    analysis: &crate::source_analysis::SourceAnalysis<'_>,
) -> Option<String> {
    let body = &source[group.start + 1..group.end - 1];
    let model = analysis.model();
    let at = token.span.start;
    if !body.contains(r"\\")
        || !config.config.breaks.enabled
        || config.config.breaks.rules.contains_key("address")
        || ["\\", "fromaddress"].iter().any(|&name| {
            analysis.declared_commands().contains(name)
                || config.config.syntax.commands.contains_key(name)
                || config.config.protect.commands.iter().any(|cmd| cmd == name)
        })
        || model.invocation_context_at(at).environment().is_some()
        || model
            .conditionals()
            .iter()
            .any(|region| region.span.contains(&at))
        || model
            .invocation_rule(at)
            .is_some_and(|r| r.origin != crate::source_model::RuleOrigin::Builtin)
        || source[token.span.end..group.start].contains(['%', '\n', '\r'])
    {
        return None;
    }
    let unit = config.config.indent.unit("mandatory-argument", "argument");
    let prefix = format!("{base}{unit}");
    if config
        .config
        .indent
        .maximum
        .is_some_and(|n| super::column(&prefix, config.config.indent.width) > n)
    {
        return None;
    }
    let newline = if source[at..syntax::line_end(source, at)].ends_with("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut output = String::from("{");
    for (i, row) in body.split(r"\\").enumerate() {
        if row.trim().is_empty()
            || !row.chars().all(|c| {
                c.is_alphanumeric() || matches!(c, ' ' | '\t' | ',' | '.' | '-' | '\'' | '/' | ':')
            })
        {
            return None;
        }
        if i == 0 {
            output.push_str(row);
            continue;
        }
        output.push_str(r"\\");
        let text = row.trim_start_matches([' ', '\t']);
        // The letter class stores the token list verbatim. A bare endline
        // after a control symbol would add a space that was absent before.
        if text.len() == row.len() {
            output.push('%');
        }
        output.push_str(newline);
        output.push_str(&prefix);
        output.push_str(text);
    }
    output.push('}');
    Some(output)
}

fn format_chemfig(
    source: &str,
    body: &Range<usize>,
    base: &str,
    single_group: bool,
    at: usize,
    analysis: &crate::source_analysis::SourceAnalysis<'_>,
    config: &CompiledConfig,
) -> Option<String> {
    let chemistry = &source[body.clone()];
    let unit = config.config.indent.unit("mandatory-argument", "argument");
    let package_context = analysis.model().invocation_context_at(at);
    let conditional = analysis
        .model()
        .conditionals()
        .iter()
        .any(|region| region.span.contains(&at));
    super::declaration_records::chemical_branches(chemistry, base, &unit).or_else(|| {
        (single_group
            && package_context.has_package("chemfig")
            && !conditional
            && config.config.wrap.mode != crate::wrap::WrapMode::Preserve
            && config.config.breaks.enabled)
            .then(|| {
                let newline = if source.contains("\r\n") {
                    "\r\n"
                } else {
                    "\n"
                };
                chemical_chain(chemistry, base, &unit, newline, config)
            })
            .flatten()
    })
}

fn declaration_header(
    source: &str,
    token: &syntax::LayoutToken,
    raw_name: &str,
    declaration: Declaration<'_>,
    analysis: &crate::source_analysis::SourceAnalysis<'_>,
) -> Option<(usize, &'static [u8])> {
    let name = declaration.name;
    let mut argument_start = token.span.end;
    let package = match declaration.context {
        Context::Any => None,
        Context::Package(package) => Some(package),
        Context::DocumentClass(class) => {
            if analysis.model().document_class() != Some(class) {
                return None;
            }
            Some(class)
        }
    };
    if package.is_some_and(|pkg| {
        !analysis
            .model()
            .invocation_context_at(token.span.start)
            .has_package(pkg)
    }) {
        return None;
    }
    if name == "longnewglossaryentry" {
        let next = crate::trivia::skip(source, argument_start);
        let separated_star = raw_name == name && source.as_bytes().get(next) == Some(&b'*');
        if raw_name != name || separated_star {
            let context = analysis.model().invocation_context_at(token.span.start);
            if context.has_package("glossaries")
                && !context.possibly_has_package("glossaries-extra")
            {
                return None;
            }
            if separated_star {
                argument_start = next + 1;
            }
        }
    }
    let signature = if matches!(
        declaration.layout,
        Layout::Records(Record::ListingsLanguage)
    ) {
        let head = crate::layout::signature_argument_ranges(
            source,
            argument_start..source.len(),
            b"om".iter().copied(),
        );
        if head
            .last()
            .is_some_and(|g| source[crate::trivia::skip(source, g.end)..].starts_with('['))
        {
            b"omomm".as_slice()
        } else {
            b"omm".as_slice()
        }
    } else {
        declaration.signature
    };
    Some((argument_start, signature))
}

struct ChemicalBond {
    gap: Range<usize>,
    start: usize,
    next_atom_end: usize,
}

fn chemical_chain_bonds(body: &str) -> Option<Vec<ChemicalBond>> {
    let mut bonds = Vec::new();
    let mut atoms = Vec::<&str>::new();
    let mut cursor = 0usize;
    while cursor < body.len() {
        let atom = if body[cursor..].starts_with("CH_2") {
            "CH_2"
        } else if body[cursor..].starts_with("CH_3") {
            "CH_3"
        } else {
            return None;
        };
        cursor += atom.len();
        atoms.push(atom);
        if cursor == body.len() {
            break;
        }
        let gap_start = cursor;
        while body.as_bytes().get(cursor) == Some(&b' ') {
            cursor += 1;
        }
        if body.as_bytes().get(cursor) != Some(&b'-') {
            return None;
        }
        let gap = gap_start..cursor;
        let bond = cursor;
        cursor += 1;
        while body.as_bytes().get(cursor) == Some(&b' ') {
            cursor += 1;
        }
        if !body[cursor..].starts_with("CH_2") && !body[cursor..].starts_with("CH_3") {
            return None;
        }
        let next_atom_end = cursor + 4;
        bonds.push(ChemicalBond {
            gap,
            start: bond,
            next_atom_end,
        });
    }
    if atoms.len() < 3
        || bonds.len() + 1 != atoms.len()
        || atoms.first() != Some(&"CH_3")
        || atoms.last() != Some(&"CH_3")
        || atoms[1..atoms.len() - 1].iter().any(|atom| *atom != "CH_2")
    {
        return None;
    }
    Some(bonds)
}

fn chemical_chain(
    body: &str,
    base: &str,
    unit: &str,
    newline: &str,
    config: &CompiledConfig,
) -> Option<String> {
    if body.contains([
        '\n', '\r', '%', '\\', '{', '}', '[', ']', '(', ')', '=', '+', ':', '\t',
    ]) || !body.is_ascii()
        || config.config.indent.maximum.is_some_and(|maximum| {
            let width = crate::wrap::display_width(base, 0, config.config.indent.width)
                + crate::wrap::display_width(unit, 0, config.config.indent.width);
            width >= maximum
        })
        || config.config.wrap.mode == crate::wrap::WrapMode::Preserve
        || !config.config.breaks.enabled
    {
        return None;
    }
    let bonds = chemical_chain_bonds(body)?;
    let tab = config.config.indent.width;
    let command_prefix =
        crate::wrap::display_width(base, 0, tab) + crate::wrap::display_width(r"\chemfig{", 0, tab);
    let initial_width = command_prefix
        + crate::wrap::display_width(body, command_prefix, tab)
        + crate::wrap::display_width("}", 0, tab);
    if initial_width <= config.config.layout.columns {
        return None;
    }
    let continuation = format!("{newline}{base}{unit}");
    let continuation_column = crate::wrap::display_width(&continuation[newline.len()..], 0, tab);
    let mut line_start = 0usize;
    let mut line_prefix_width = command_prefix;
    let mut edits = Vec::new();
    for ChemicalBond {
        gap,
        start: bond,
        next_atom_end,
    } in bonds
    {
        let final_segment = next_atom_end == body.len();
        let current_width = line_prefix_width
            + crate::wrap::display_width(&body[line_start..next_atom_end], line_prefix_width, tab)
            + usize::from(final_segment);
        if current_width > config.config.layout.columns {
            if gap.start <= line_start {
                return None;
            }
            let previous_width = line_prefix_width
                + crate::wrap::display_width(&body[line_start..gap.start], line_prefix_width, tab);
            if previous_width > config.config.layout.columns {
                return None;
            }
            edits.push((gap, continuation.clone()));
            line_start = bond;
            line_prefix_width = continuation_column;
            let continued_width = line_prefix_width
                + crate::wrap::display_width(
                    &body[line_start..next_atom_end],
                    line_prefix_width,
                    tab,
                )
                + usize::from(final_segment);
            if continued_width > config.config.layout.columns {
                return None;
            }
        }
    }
    if edits.is_empty() {
        return None;
    }
    let mut output = String::with_capacity(body.len() + edits.len() * continuation.len());
    let mut copied = 0;
    for (range, replacement) in edits {
        output.push_str(&body[copied..range.start]);
        output.push_str(&replacement);
        copied = range.end;
    }
    output.push_str(&body[copied..]);
    Some(output)
}

fn long_key_list(
    source: &str,
    group: &Range<usize>,
    config: &CompiledConfig,
    listings: bool,
) -> Option<String> {
    let newline = if source[group.start..syntax::line_end(source, group.start)].ends_with("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let body = &source[group.start + 1..group.end - 1];
    if body.contains(['%', '\n'])
        || super::column(
            &source[syntax::line_start(source, group.start)..group.end],
            config.config.indent.width,
        ) <= config.config.layout.columns
    {
        return None;
    }
    if config.config.align_equals()
        && let Some(text) = super::literal_list::render(
            source,
            group,
            config,
            newline,
            super::literal_list::Layout::Declaration { listings },
        )
    {
        return Some(text);
    }
    let entries = crate::packages::keys::definition_entries(body);
    let eligible = entries.len() >= 2
        && entries.iter().all(|range| {
            body[range.clone()]
                .trim_end_matches(',')
                .split_once('=')
                .is_some_and(|(key, value)| {
                    let key = key.trim();
                    !key.is_empty()
                        && key.bytes().all(|b| b.is_ascii_alphabetic())
                        && (!listings || simple_listing_option(key))
                        && !value.trim().is_empty()
                })
        });
    if eligible
        && let Some(text) = super::format_key_entries(source, group.clone(), config, newline)
    {
        let aligned = config
            .config
            .align_equals()
            .then(|| {
                super::align_group_equals(&text, config, Some(config.config.layout.columns), None)
            })
            .flatten();
        return Some(aligned.unwrap_or(text));
    }
    None
}

fn render_declaration(
    source: &str,
    config: &CompiledConfig,
    call: &DeclarationCall<'_>,
    class_keywords: bool,
    edits: &mut EditPlan<'_>,
) {
    let DeclarationCall {
        declaration,
        token,
        base,
        groups,
        arity,
    } = *call;
    let name = declaration.name;
    let start = token.span.start;
    let options = &config.config.arguments;
    let group = groups.last().expect("parsed declaration argument");
    let ending = source[start..]
        .split_once('\n')
        .map_or_else(|| source.contains("\r\n"), |(line, _)| line.ends_with('\r'));
    let newline = if ending { "\r\n" } else { "\n" };
    if matches!(declaration.layout, Layout::BookmarkDefinitions) {
        if let Some(text) = crate::packages::links_color_columns::bookmark_definitions(
            &source[group.clone()],
            base,
            &config.config.indent.unit("mandatory-argument", "argument"),
        ) {
            edits.replace(group.clone(), text);
        }
        return;
    }
    if matches!(declaration.layout, Layout::Chemistry) {
        if let Some(text) = super::declaration_records::chemical_branches(
            &source[group.start + 1..group.end - 1],
            base,
            &config.config.indent.unit("mandatory-argument", "argument"),
        ) {
            edits.replace(group.start + 1..group.end - 1, text);
        }
        return;
    }
    if let Layout::Records(record) = declaration.layout {
        if (matches!(record, Record::ListingsLanguage) && groups.len() >= 2)
            || groups.len() == arity && groups.iter().all(|g| source.as_bytes()[g.start] == b'{')
        {
            let target = match record {
                Record::Glossary => &groups[1],
                Record::FontShape => &groups[4],
                Record::Bib | Record::Hyphenation | Record::ListingsLanguage => group,
            };
            let width = config.config.layout.columns;
            let expand = options.mode == crate::argument_layout::ArgumentsMode::Expand
                || source[target.clone()].contains('\n')
                || source[start - base.len()..target.end]
                    .lines()
                    .any(|line| super::column(line, config.config.indent.width) > width);
            let body = target.start + 1..target.end - 1;
            if let Some(text) = super::declaration_records::format(
                name,
                &source[target.clone()],
                base,
                newline,
                expand,
                class_keywords,
                config,
            ) {
                edits.replace(body, text);
            }
        }
        return;
    }
    if matches!(declaration.layout, Layout::ListingsSet) && !options.listings_literate {
        return;
    }
    let body = group.start + 1..group.end - 1;
    let unit = config.config.indent.unit("mandatory-argument", "argument");
    if matches!(declaration.layout, Layout::GraphicsPaths) {
        if let Some(rendered) = graphics_paths(
            &source[body.clone()],
            base,
            &unit,
            newline,
            options.graphics_paths,
            super::column(
                &source[start - base.len()..group.end],
                config.config.indent.width,
            ),
            config.config.layout.columns,
        ) {
            edits.replace(body, rendered);
        }
    } else {
        for entry in crate::packages::keys::definition_entries(&source[body.clone()]) {
            listings_entry(
                source,
                body.start + entry.start..body.start + entry.end,
                body.end,
                base,
                &unit,
                newline,
                edits,
            );
        }
    }
}

fn listings_entry(
    source: &str,
    entry: Range<usize>,
    body_end: usize,
    base: &str,
    unit: &str,
    newline: &str,
    edits: &mut EditPlan<'_>,
) {
    let at = entry.start;
    let entry = &source[entry];
    let Some((key, value)) = entry.trim_end_matches(',').split_once('=') else {
        return;
    };
    if key.trim() != "literate" {
        return;
    }
    let start = at + key.len() + 1;
    let value = value.trim_end_matches(|c: char| c.is_ascii_whitespace());
    let key_at = at + key.len() - key.trim_start().len();
    let line = source[..key_at].rsplit('\n').next().unwrap_or("");
    let inline = !line.trim_matches([' ', '\t']).is_empty();
    let key_indent = if inline {
        format!("{base}{unit}")
    } else {
        line.to_owned()
    };
    let Some(mut rendered) = literate(value, &format!("{newline}{key_indent}{unit}")) else {
        return;
    };
    let mut end = start + value.len();
    if inline {
        let lead = format!("{newline}{key_indent}");
        let previous_break = edits
            .last_replacement()
            .is_some_and(|(r, text)| r.end == key_at && text.ends_with(&lead));
        rendered.insert_str(0, &source[key_at..start]);
        if !previous_break {
            rendered.insert_str(0, &lead);
        }
    }
    let after = &source[end..body_end];
    let spaces = after.len() - after.trim_start_matches([' ', '\t']).len();
    if after[spaces..].starts_with(',') {
        let comma = end + spaces + 1;
        let tail = &source[comma..body_end];
        let next = comma + tail.len() - tail.trim_start_matches([' ', '\t']).len();
        rendered.push(',');
        end = if source[next..].starts_with('%') {
            comma
        } else {
            next
        };
        if next < body_end && !source[next..].starts_with(['\r', '\n', '%']) {
            rendered.push_str(newline);
            rendered.push_str(&key_indent);
        }
    }
    if end == body_end {
        rendered.push_str(newline);
        rendered.push_str(base);
    }
    edits.replace(if inline { key_at } else { start }..end, rendered);
}

fn graphics_paths(
    body: &str,
    base: &str,
    unit: &str,
    newline: &str,
    mode: ForeachListMode,
    width: usize,
    limit: usize,
) -> Option<String> {
    let mut cursor = 0;
    let mut paths = Vec::new();
    while cursor < body.len() {
        match body.as_bytes()[cursor] {
            b'{' => {
                let end = syntax::balanced_end(body, cursor, b'{', b'}')?;
                let path = &body[cursor + 1..end - 1];
                if path.is_empty() || path.contains(['{', '}', '\\', '%', '\n', '\r', '#']) {
                    return None;
                }
                paths.push(&body[cursor..end]);
                cursor = end;
            }
            b'%' => {
                let (comment, _) = body[cursor + 1..].split_once('\n')?;
                if !comment.trim().is_empty() {
                    return None;
                }
                cursor += comment.len() + 2;
            }
            c if c.is_ascii_whitespace() => cursor += 1,
            _ => return None,
        }
    }
    if paths.len() < 2 || mode == ForeachListMode::Auto && !body.contains('\n') && width <= limit {
        return None;
    }
    let mut result = String::new();
    for path in paths {
        result.push('%');
        result.push_str(newline);
        result.push_str(base);
        result.push_str(unit);
        result.push_str(path);
    }
    result.push('%');
    result.push_str(newline);
    result.push_str(base);
    Some(result)
}

fn literate(value: &str, continuation: &str) -> Option<String> {
    if value.contains('%') {
        return None;
    }
    let whitespace = |s: &str| {
        s.len()
            - s.trim_start_matches(|c: char| c.is_ascii_whitespace())
                .len()
    };
    let mut pos = whitespace(value);
    let starred = value.as_bytes().get(pos) == Some(&b'*');
    pos += usize::from(starred);
    let mut rules: Vec<Range<usize>> = Vec::new();
    loop {
        pos += whitespace(&value[pos..]);
        if pos == value.len() {
            break;
        }
        let start = pos;
        for _ in 0..2 {
            pos = syntax::balanced_end(value, pos, b'{', b'}')?;
            pos += whitespace(&value[pos..]);
        }
        if value.as_bytes().get(pos) == Some(&b'{') {
            let end = syntax::balanced_end(value, pos, b'{', b'}')?;
            let count = &value[pos + 1..end - 1];
            if count.is_empty() || !count.bytes().all(|c| c.is_ascii_digit()) {
                return None;
            }
            pos = end;
        } else if value.as_bytes().get(pos)?.is_ascii_digit() {
            pos += 1;
        } else {
            return None;
        }
        rules.push(start..pos);
    }
    if rules.len() < 2 {
        return None;
    }
    let mut result = if starred {
        String::from("*")
    } else {
        String::new()
    };
    for rule in rules {
        result.push_str(continuation);
        result.push_str(&value[rule]);
    }
    Some(result)
}

// These listings options take ordinary keyval values. Delimiters, literate mappings
// and language-definition syntax have their own readers.
pub(super) fn simple_listing_option(key: &str) -> bool {
    matches!(
        key,
        "language"
            | "basicstyle"
            | "keywordstyle"
            | "commentstyle"
            | "stringstyle"
            | "identifierstyle"
            | "numbers"
            | "numberstyle"
            | "numbersep"
            | "stepnumber"
            | "showspaces"
            | "showtabs"
            | "showstringspaces"
            | "breaklines"
            | "breakatwhitespace"
            | "columns"
            | "keepspaces"
            | "tabsize"
            | "frame"
            | "captionpos"
            | "firstnumber"
            | "backgroundcolor"
            | "rulecolor"
            | "xleftmargin"
            | "xrightmargin"
    )
}
