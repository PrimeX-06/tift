use super::StageText;
use super::StageTrace;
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
    Trees,
    PlotTables,
    Foreach,
    Consecutive,
    TrailingComments,
}

impl TexRule {
    const ORDER: &[Self] = &[
        Self::Macros,
        Self::Math,
        Self::Arguments,
        Self::ProseSpaces,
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
        Self::Trees,
        Self::PlotTables,
        Self::Foreach,
        Self::Consecutive,
        Self::TrailingComments,
    ];

    const fn name(self) -> &'static str {
        match self {
            Self::Macros => "macro-bodies",
            Self::Math => "math",
            Self::Arguments => "arguments",
            Self::ProseSpaces => "prose-spaces",
            Self::Description => "description",
            Self::TextBefore => "text-before",
            Self::Alignment => "alignment",
            Self::TextAfter => "text-after",
            Self::WhitespaceAfter => "whitespace-after",
            Self::Code => "code",
            Self::MathFinal => "math-final",
            Self::MacrosFinal => "macro-bodies-final",
            Self::WhitespaceFinal => "whitespace-final",
            Self::ColumnSpecs => "column-specs",
            Self::Trees => "trees",
            Self::PlotTables => "pgfplots-tables",
            Self::Foreach => "foreach-lists",
            Self::Consecutive => "consecutive-arguments",
            Self::TrailingComments => "trailing-comments",
        }
    }

    const fn bit(self) -> u32 {
        1 << self as u8
    }

    fn local_edits(
        self,
        source: &str,
        config: &CompiledConfig,
        parsing: &mut ParseContext<'_>,
    ) -> Result<crate::edit_plan::RuleEdits, FormatError> {
        match self {
            Self::ProseSpaces => crate::wrap::prose_space_edits(source, config, parsing),
            Self::Description => crate::description::list_edits(source, config, parsing),
            Self::ColumnSpecs => crate::alignment::preamble_edits(source, config, parsing),
            Self::Trees => crate::tree_layout::tree_edits(source, config, parsing),
            Self::PlotTables => crate::pgfplots_table::table_edits(source, config, parsing),
            Self::Foreach => crate::foreach::list_edits(source, config, parsing),
            _ => unreachable!("nonlocal rule cannot submit to the local layout batch"),
        }
    }
}

use TexRule::{
    Alignment, Arguments, Code, ColumnSpecs, Consecutive, Description, Foreach, Macros,
    MacrosFinal, Math, MathFinal, PlotTables, ProseSpaces, TextAfter, TextBefore, TrailingComments,
    Trees, WhitespaceAfter, WhitespaceFinal,
};
const CLEANUP_INPUTS: u32 =
    Math.bit() | Arguments.bit() | TextBefore.bit() | Alignment.bit() | TextAfter.bit();

#[derive(Default)]
struct RuleState {
    changed: u32,
    code_activity: Option<crate::code_layout::Activity>,
    math_recheck: bool,
    column_edits: Option<crate::edit_plan::EditPlan<'static>>,
}

impl RuleState {
    fn enabled(
        &mut self,
        rule: TexRule,
        text: &str,
        kind: FileKind,
        config: &CompiledConfig,
    ) -> bool {
        let settings = &config.config;
        match rule {
            Macros => syntax::macro_layout_active(text, config),
            Math => crate::math_layout::is_active(text, config),
            Arguments => crate::argument_layout::is_active(text, config),
            ProseSpaces => {
                kind == FileKind::Tex
                    && settings.wrap.mode == "preserve"
                    && settings.wrap.collapse_spaces
                    && text.contains("  ")
            }
            Description => {
                settings.wrap.align_description
                    && text.contains("description")
                    && text.contains(r"\item")
            }
            TextBefore => crate::wrap::is_active(config, crate::wrap::Stage::Before),
            Alignment => settings.alignment.enabled,
            TextAfter => crate::wrap::is_active(config, crate::wrap::Stage::After),

            WhitespaceAfter => super::whitespace_cleanup_needed(text, config),
            Code => {
                let activity = crate::code_layout::activity(text, config);
                self.code_activity = Some(activity);
                activity.active()
            }
            MathFinal => {
                self.changed & Code.bit() != 0
                    && self.math_recheck
                    && crate::math_layout::is_active(text, config)
            }
            MacrosFinal => self.changed & (Code.bit() | CLEANUP_INPUTS) != 0,
            WhitespaceFinal => {
                (self.changed & Macros.bit() != 0
                    || self
                        .code_activity
                        .is_some_and(crate::code_layout::Activity::active))
                    && super::whitespace_cleanup_needed(text, config)
            }
            ColumnSpecs => {
                settings.alignment.column_spec != crate::alignment::ColumnSpecLayout::Preserve
                    || settings
                        .alignment
                        .rules
                        .values()
                        .any(|rule| rule.column_spec.is_some())
            }
            Trees => {
                settings.trees.mode != crate::tree_layout::TreeMode::Preserve
                    || settings.trees.dirtree && text.contains(r"\dirtree")
            }
            PlotTables => {
                settings.breaks.enabled
                    && (settings.breaks.pgfplots_tables && text.contains(r"\addplot")
                        || settings.breaks.pgfplots_named_tables
                            && text.contains(r"\pgfplotstableread"))
            }
            Foreach => {
                settings.arguments.foreach_lists
                    != crate::argument_layout::ForeachListMode::Preserve
            }
            Consecutive => settings.arguments.align_consecutive,
            TrailingComments => settings.comments.align_trailing,
        }
    }

    fn apply<'s>(
        &mut self,
        rule: TexRule,
        source: &'s str,
        kind: FileKind,
        config: &CompiledConfig,
        parsing: &mut ParseContext<'_>,
    ) -> Result<StageText<'s>, FormatError> {
        let result = match rule {
            Macros | MacrosFinal => {
                syntax::format_macro_definitions_with_context(source, config, parsing)
            }
            Math | MathFinal => {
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
            ProseSpaces | Description | ColumnSpecs | Trees | PlotTables | Foreach => rule
                .local_edits(source, config, parsing)?
                .edits
                .resolve_first_wins()
                .apply_borrowing(source),
            Consecutive => crate::argument_layout::consecutive::format(source, config, parsing),
            TrailingComments => crate::wrap::align_comments_after_edits(
                source,
                config,
                parsing,
                self.column_edits.take().unwrap_or_default(),
            ),
        };
        result.map(StageText::from)
    }
}

pub(super) fn format_tex_rules(
    text: &mut StageText<'_>,
    kind: FileKind,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
    trace: &mut Option<&mut Vec<StageTrace>>,
    details: &mut Option<&mut crate::trace::DetailJournal>,
) -> Result<(), FormatError> {
    let mut state = RuleState::default();
    let mut batch = crate::edit_plan::LayoutBatch::default();
    let settings = &config.config;
    for &rule in TexRule::ORDER {
        let local = matches!(
            rule,
            ProseSpaces | Description | ColumnSpecs | Trees | PlotTables | Foreach
        );
        if (!local || batch.requires_snapshot())
            && let Some(output) = batch.flush(text)?
        {
            *text = StageText::owned(output);
        }
        text.bind(parsing);
        // The two horizontal alignment passes share token positions. When
        // individual trace stages are requested, materialize each stage for
        // its own timing, coordinates and diff.
        if matches!(rule, Consecutive)
            && settings.arguments.align_consecutive
            && settings.comments.align_trailing
            && trace.is_none()
        {
            state.column_edits = Some(crate::argument_layout::consecutive::collect_edits(
                text, config, parsing,
            )?);
            continue;
        }
        if matches!(rule, WhitespaceAfter) && state.changed & CLEANUP_INPUTS == 0 {
            continue;
        }
        let enabled = state.enabled(rule, text, kind, config);
        if local && enabled && trace.is_none() {
            let mut proposals = rule.local_edits(text, config, parsing)?;
            if batch.affects(&proposals.reads) {
                if let Some(output) = batch.flush(text)? {
                    *text = StageText::owned(output);
                    text.bind(parsing);
                }
                proposals = rule.local_edits(text, config, parsing)?;
            }
            batch.queue(text, proposals);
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
    if let Some(output) = batch.flush(text)? {
        *text = StageText::owned(output);
    }
    Ok(())
}
