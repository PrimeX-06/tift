use super::DocumentInput;
use super::StageTrace;
use crate::edit_plan::RuleEdits;
use crate::parse_context::ParseContext;
use crate::{CompiledConfig, FileKind, FormatError, syntax};

/// Each rule reads the preceding rule's output. Follow-up passes consult the
/// edit status of their prerequisites, including on the untraced entry point.
#[derive(Clone, Copy)]
enum TexRule {
    Macros,
    Math,
    Arguments,
    ProseSpaces,
    Typography,
    Description,
    TextBefore,
    Alignment,
    TextAfter,
    WhitespaceAfter,
    Code,
    MathFinal,
    MacrosFinal,
    WhitespaceFinal,
    ColumnSpecs,
    FlushFields,
    IndexPages,
    Bytefield,
    Tabbing,
    Glosses,
    ExPex,
    Trees,
    PlotTables,
    PlotOptions,
    EtoolboxExpressions,
    Foreach,
    Consecutive,
    Easylist,
    TrailingComments,
}

impl TexRule {
    const ORDER: &[Self] = &[
        Self::Macros,
        Self::Math,
        Self::Arguments,
        Self::ProseSpaces,
        Self::Typography,
        Self::Description,
        Self::TextBefore,
        Self::Alignment,
        Self::TextAfter,
        Self::WhitespaceAfter,
        Self::Code,
        Self::MathFinal,
        Self::MacrosFinal,
        Self::WhitespaceFinal,
        Self::ColumnSpecs,
        Self::FlushFields,
        Self::IndexPages,
        Self::Bytefield,
        Self::Tabbing,
        Self::Glosses,
        Self::ExPex,
        Self::Trees,
        Self::PlotTables,
        Self::PlotOptions,
        Self::EtoolboxExpressions,
        Self::Foreach,
        Self::Consecutive,
        Self::Easylist,
        Self::TrailingComments,
    ];

    const fn name(self) -> &'static str {
        match self {
            Self::Macros => "macro-bodies",
            Self::Math => "math",
            Self::Arguments => "arguments",
            Self::ProseSpaces => "prose-spaces",
            Self::Typography => "prose-typography",
            Self::Description => "description",
            Self::TextBefore => "text-before",
            Self::Alignment => "alignment",
            Self::TextAfter => "text-after",
            Self::WhitespaceAfter => "whitespace-after",
            Self::Code => "code",
            Self::MathFinal => "math-final",
            Self::MacrosFinal => "macro-bodies-final",
            Self::WhitespaceFinal => "whitespace-final",
            Self::FlushFields => "flush-fields",
            Self::IndexPages => "index-pages",
            Self::Bytefield => "bytefield",
            Self::Tabbing => "tabbing",
            Self::Glosses => "gb4e-glosses",
            Self::ExPex => "expex-gloss-layers",
            Self::ColumnSpecs => "column-specs",
            Self::Trees => "trees",
            Self::PlotTables => "pgfplots-tables",
            Self::PlotOptions => "pgfplots-error-bar-options",
            Self::EtoolboxExpressions => "etoolbox-boolean-expressions",
            Self::Foreach => "foreach-lists",
            Self::Consecutive => "consecutive-arguments",
            Self::Easylist => "easylist-lists",
            Self::TrailingComments => "trailing-comments",
        }
    }

    const fn bit(self) -> u32 {
        1 << self as u8
    }

    fn can_batch(self, text: &str, config: &CompiledConfig) -> bool {
        match self {
            Self::ProseSpaces
            | Self::Description
            | Self::IndexPages
            | Self::FlushFields
            | Self::Bytefield
            | Self::Tabbing
            | Self::Glosses
            | Self::ExPex
            | Self::ColumnSpecs
            | Self::Trees
            | Self::PlotTables
            | Self::PlotOptions
            | Self::EtoolboxExpressions
            | Self::Foreach
            | Self::Consecutive
            | Self::Easylist
            | Self::TrailingComments => true,
            Self::Alignment => crate::alignment::single_pass_alignment(text, config),
            _ => false,
        }
    }

    fn local_edits(
        self,
        source: &str,
        config: &CompiledConfig,
        parsing: &mut ParseContext<'_>,
        joined: &mut bool,
        combine_columns: bool,
    ) -> Result<RuleEdits, FormatError> {
        match self {
            Self::Consecutive => {
                let plan =
                    crate::argument_layout::consecutive::collect_edits(source, config, parsing)?;
                if combine_columns {
                    crate::wrap::comment_edits(source, config, parsing, plan)
                } else {
                    Ok(plan)
                }
            }
            Self::TrailingComments => {
                let output =
                    crate::packages::code_algorithms::align_comments(source, config, parsing)?;
                let aligned = match output {
                    std::borrow::Cow::Borrowed(_) => source.to_owned(),
                    std::borrow::Cow::Owned(output) => output,
                };
                let comments =
                    crate::wrap::comment_edits(&aligned, config, parsing, RuleEdits::default())?;
                if comments.edits.is_empty() && aligned == source {
                    Ok(comments)
                } else {
                    let mut edits = RuleEdits::default();
                    let final_text = comments.edits.apply_ordered(&aligned)?;
                    edits.edits.replace(0..source.len(), final_text);
                    edits.reads.push(0..source.len());
                    Ok(edits)
                }
            }
            Self::Alignment => crate::alignment::indented_edits(source, config, parsing, joined),
            Self::ProseSpaces => crate::wrap::prose_spacing(source, config, parsing, false, false),
            Self::Typography => crate::wrap::prose_spacing(source, config, parsing, true, false),
            Self::Description => crate::description::list_edits(source, config, parsing),
            Self::FlushFields => super::flush_layout::collect(source, config, parsing),
            Self::IndexPages => super::structured_lines::index_pages(source, config, parsing),
            Self::Bytefield => super::structured_lines::bytefield(source, config, parsing),
            Self::Tabbing => super::structured_lines::tabbing(source, config, parsing),
            Self::Glosses => crate::packages::gb4e::align(source, config, parsing),
            Self::ExPex => crate::packages::expex::format(source, config, parsing),
            Self::ColumnSpecs => crate::alignment::preamble_edits(source, config, parsing),
            Self::Trees => crate::tree_layout::tree_edits(source, config, parsing),
            Self::PlotTables => crate::pgfplots_table::table_edits(source, config, parsing),
            Self::PlotOptions => {
                crate::packages::pgfplots_options::error_bar_option_edits(source, config, parsing)
            }
            Self::EtoolboxExpressions => {
                crate::packages::etoolbox::expression_edits(source, config, parsing)
            }
            Self::Foreach => crate::foreach::list_edits(source, config, parsing),
            Self::Easylist => crate::easylist::collect_edits(source, config, parsing),
            _ => unreachable!("nonlocal rule cannot submit to the local layout batch"),
        }
    }
}

use TexRule::{
    Alignment, Arguments, Code, ColumnSpecs, Consecutive, Description, Easylist,
    EtoolboxExpressions, Foreach, Macros, MacrosFinal, Math, MathFinal, PlotOptions, PlotTables,
    ProseSpaces, TextAfter, TextBefore, TrailingComments, Trees, WhitespaceAfter, WhitespaceFinal,
};
const CLEANUP_INPUTS: u32 =
    Math.bit() | Arguments.bit() | TextBefore.bit() | Alignment.bit() | TextAfter.bit();

#[derive(Default)]
struct RuleState {
    changed: u32,
    code_activity: Option<crate::code_layout::Activity>,
    math_recheck: bool,
}

impl RuleState {
    fn configured(&self, rule: TexRule, kind: FileKind, config: &CompiledConfig) -> bool {
        let settings = &config.config;
        match rule {
            TexRule::IndexPages => settings.whitespace.index_page_spacing,
            TexRule::Typography => {
                kind == FileKind::Tex
                    && (settings.whitespace.pangu || settings.whitespace.normalize_punctuation)
            }
            ProseSpaces => {
                kind == FileKind::Tex
                    && settings.wrap.mode == "preserve"
                    && settings.wrap.collapse_spaces
            }
            Description => settings.wrap.description_mode != crate::wrap::LabelMode::Inline,
            TextBefore => crate::wrap::is_active(config, crate::wrap::Stage::Before),
            Alignment
            | TexRule::FlushFields
            | TexRule::Bytefield
            | TexRule::Tabbing
            | TexRule::Glosses
            | TexRule::ExPex => settings.alignment.enabled,
            TextAfter => crate::wrap::is_active(config, crate::wrap::Stage::After),
            MathFinal => self.changed & Code.bit() != 0 && self.math_recheck,
            MacrosFinal => self.changed & (Code.bit() | CLEANUP_INPUTS) != 0,
            WhitespaceFinal => {
                self.changed & Macros.bit() != 0
                    || self
                        .code_activity
                        .is_some_and(crate::code_layout::Activity::active)
            }
            ColumnSpecs => {
                settings.alignment.column_spec != crate::alignment::ColumnSpecLayout::Preserve
                    || settings
                        .alignment
                        .rules
                        .values()
                        .any(|rule| rule.column_spec.is_some())
            }
            Trees => settings.trees.forest || settings.trees.qtree || settings.trees.dirtree,
            PlotTables => {
                settings.breaks.enabled
                    && (settings.breaks.pgfplots_tables || settings.breaks.pgfplots_named_tables)
            }
            Foreach => {
                settings.arguments.foreach_lists
                    != crate::argument_layout::ForeachListMode::Preserve
            }
            Consecutive => settings.arguments.align_consecutive,
            Easylist => settings.breaks.enabled,
            TrailingComments => settings.comments.align_trailing,
            _ => true,
        }
    }

    fn enabled(&mut self, rule: TexRule, text: &str, config: &CompiledConfig) -> bool {
        let settings = &config.config;
        match rule {
            Macros => syntax::macro_layout_active(text, config),
            Math | MathFinal => crate::math_layout::is_active(text, config),
            Arguments => crate::argument_layout::is_active(text, config),
            TexRule::IndexPages => text.contains("{theindex}") && text.contains(','),
            TexRule::FlushFields => ["flushleft", "flushright"]
                .iter()
                .any(|name| text.contains(name) && super::flush_layout::enabled(config, name)),
            TexRule::Bytefield => text.contains("{bytefield}") && text.contains(r"\bitbox"),
            TexRule::Tabbing => text.contains("{tabbing}"),
            TexRule::Glosses => text.contains(r"\gll") && text.contains("{exe}"),
            TexRule::ExPex => text.contains(r"\begingl") && text.contains(r"\gla"),
            ProseSpaces => text.contains("  "),
            Description => {
                ["description", "compactdesc", "asparadesc"]
                    .iter()
                    .any(|name| text.contains(name))
                    && text.contains(r"\item")
            }
            WhitespaceAfter | WhitespaceFinal => super::whitespace_cleanup_needed(text, config),
            Code => {
                let activity = crate::code_layout::activity(text, config);
                self.code_activity = Some(activity);
                activity.active()
            }
            Trees => {
                settings.trees.forest && text.contains("forest")
                    || settings.trees.qtree && text.contains(r"\Tree")
                    || settings.trees.dirtree && text.contains(r"\dirtree")
            }
            Easylist => text.contains(r"\begin{easylist}"),
            PlotTables => {
                settings.breaks.pgfplots_tables && text.contains(r"\addplot")
                    || settings.breaks.pgfplots_named_tables && text.contains(r"\pgfplotstableread")
            }
            EtoolboxExpressions => text.contains(r"\ifboolexpr"),
            PlotOptions => {
                text.contains(r"\addplot") && text.contains("error bars/")
                    || [
                        r"\begin{axis}",
                        r"\begin{semilogxaxis}",
                        r"\begin{semilogyaxis}",
                        r"\begin{loglogaxis}",
                        r"\begin{polaraxis}",
                        r"\begin{ternaryaxis}",
                        r"\begin{smithchartaxis}",
                        r"\begin{smithchart}",
                        r"\begin{groupplot}",
                    ]
                    .iter()
                    .any(|environment| text.contains(environment))
            }
            _ => true,
        }
    }

    fn apply<'s>(
        &mut self,
        rule: TexRule,
        source: &'s str,
        kind: FileKind,
        config: &CompiledConfig,
        parsing: &mut ParseContext<'_>,
    ) -> Result<DocumentInput<'s>, FormatError> {
        let result = match rule {
            Macros | MacrosFinal => {
                syntax::format_macro_definitions_with_context(source, config, parsing)
            }
            Math | MathFinal => {
                if config.config.breaks.enabled
                    && config.config.math.wrap == crate::math_layout::MathWrap::Break
                    && source.contains("substack")
                    && let std::borrow::Cow::Owned(text) =
                        super::breaks::break_substacks(source, kind, config, parsing)?
                {
                    return Ok(
                        match crate::math_layout::format_math_with_context(
                            &text, kind, config, parsing,
                        )? {
                            std::borrow::Cow::Borrowed(_) => DocumentInput::owned(text),
                            std::borrow::Cow::Owned(output) => DocumentInput::owned(output),
                        },
                    );
                }
                crate::math_layout::format_math_with_context(source, kind, config, parsing)
            }
            Arguments => {
                crate::argument_layout::format_arguments_with_context(source, config, kind, parsing)
            }
            TextBefore => crate::wrap::format_text_with_context(
                source,
                config,
                crate::wrap::Stage::Before,
                parsing,
            ),
            Alignment => {
                crate::alignment::format_alignment_after_indent(source, kind, config, parsing)
            }
            TextAfter => crate::wrap::format_text_with_context(
                source,
                config,
                crate::wrap::Stage::After,
                parsing,
            ),
            WhitespaceAfter | WhitespaceFinal => {
                return super::clean_whitespace_parsed(source, config, parsing, None);
            }
            Code => {
                let output = crate::code_layout::format_code_with_context(
                    source,
                    kind,
                    config,
                    parsing,
                    self.code_activity.expect("code eligibility checked"),
                )?;
                self.math_recheck = output.math_recheck;
                Ok(output.text)
            }
            TexRule::Typography
            | TexRule::IndexPages
            | TexRule::FlushFields
            | TexRule::Bytefield
            | TexRule::Tabbing
            | TexRule::Glosses
            | TexRule::ExPex
            | ProseSpaces
            | Description
            | ColumnSpecs
            | Trees
            | PlotTables
            | PlotOptions
            | EtoolboxExpressions
            | Foreach
            | Consecutive
            | Easylist
            | TrailingComments => rule
                .local_edits(source, config, parsing, &mut false, false)?
                .edits
                .resolve_first_wins()
                .apply_borrowing(source),
        };
        result.map(DocumentInput::from)
    }
}

fn flush_batch(
    batch: &mut crate::edit_plan::LayoutBatch,
    text: &mut DocumentInput<'_>,
    parsing: &mut ParseContext<'_>,
) -> Result<(), FormatError> {
    if let Some((output, change)) = batch.flush_with_change(text)? {
        let output = std::sync::Arc::new(output);
        parsing.bind_batch_change(text, &output, change);
        *text = DocumentInput::Shared(output);
    }
    Ok(())
}

pub(super) fn format_tex_rules(
    text: &mut DocumentInput<'_>,
    kind: FileKind,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
    trace: &mut Option<&mut Vec<StageTrace>>,
    details: &mut Option<&mut crate::trace::DetailJournal>,
) -> Result<(), FormatError> {
    let mut state = RuleState::default();
    let mut batch = crate::edit_plan::LayoutBatch::default();
    let settings = &config.config;
    let batchable = trace.is_none() && crate::parse_context::position_independent_grammar(config);
    let combine_columns =
        batchable && settings.arguments.align_consecutive && settings.comments.align_trailing;
    for &rule in TexRule::ORDER {
        if matches!(rule, WhitespaceAfter) && state.changed & CLEANUP_INPUTS == 0 {
            continue;
        }
        let configured = state.configured(rule, kind, config);
        if trace.is_none() && (!configured || matches!(rule, TrailingComments) && combine_columns) {
            continue;
        }
        if !batch.is_empty()
            && match rule {
                WhitespaceAfter | WhitespaceFinal => {
                    !super::whitespace_cleanup_in(batch.fragments(text), config)
                }
                Code if !batch.requires_snapshot() => !state.enabled(rule, text, config),
                MacrosFinal if !batch.requires_snapshot() => {
                    !syntax::macro_layout_active(text, config)
                }
                _ => false,
            }
        {
            continue;
        }
        if batch.requires_snapshot() {
            flush_batch(&mut batch, text, parsing)?;
        }
        let local = batchable && configured && rule.can_batch(text, config);
        if !local {
            flush_batch(&mut batch, text, parsing)?;
        }
        text.bind(parsing);
        let enabled = configured && state.enabled(rule, text, config);
        if local && enabled {
            let mut joined = false;
            let proposals = rule.local_edits(text, config, parsing, &mut joined, combine_columns);
            let proposals = if !batch.is_empty()
                && proposals
                    .as_ref()
                    .map_or(true, |rule| batch.conflicts(rule))
            {
                flush_batch(&mut batch, text, parsing)?;
                joined = false;
                rule.local_edits(text, config, parsing, &mut joined, combine_columns)?
            } else {
                proposals?
            };
            if batch.queue(text, proposals) {
                state.changed |= rule.bit();
                if !batch.requires_snapshot() && text.contains('\\') {
                    let analysis = parsing
                        .snapshot(text, false, false)?
                        .analysis(&config.config);
                    batch.observe_declarations(analysis.model());
                }
            }
            if joined {
                flush_batch(&mut batch, text, parsing)?;
                if let std::borrow::Cow::Owned(output) =
                    crate::alignment::recheck_joined_cells(text, kind, config, parsing)?
                {
                    *text = DocumentInput::owned(output);
                }
            }
            continue;
        }
        let edited = super::optional_stage(
            rule.name(),
            text,
            trace,
            details,
            config,
            enabled,
            |source| state.apply(rule, source, kind, config, parsing),
        )?;
        if edited {
            state.changed |= rule.bit();
        }
    }
    flush_batch(&mut batch, text, parsing)
}
