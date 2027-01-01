use super::DocumentInput;
use super::StageTrace;
use crate::edit_plan::RuleEdits;
use crate::parse_context::ParseContext;
use crate::{CompiledConfig, FileKind, FormatError, syntax};

// The declaration order fixes both rule bits and execution order. Dispatch expands
// to direct matches; local rules share the fallback unless they provide one.
macro_rules! tex_rules {
    (
        context($state:ident, $source:ident, $kind:ident, $config:ident, $parsing:ident,
            $joined:ident, $combine_columns:ident, $settings:ident, $batch:ident);
        $(
            $variant:ident($name:literal) {
                $(configured: $configured:expr,)?
                $(enabled: $enabled:expr,)?
                dispatch: $mode:ident($($dispatch:tt)*)
            }
        ),+ $(,)?
    ) => {
        /// Each rule reads the preceding rule's output. Follow-up passes consult the
        /// edit status of their prerequisites, including on the untraced entry point.
        #[derive(Clone, Copy)]
        enum TexRule {
            $($variant),+
        }

        impl TexRule {
            const ORDER: &[Self] = &[$(Self::$variant),+];

            const fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name),+
                }
            }

            const fn bit(self) -> u64 {
                1 << self as u8
            }

            fn can_batch(self, $source: &str, $config: &CompiledConfig) -> bool {
                match self {
                    $(Self::$variant => tex_rules!(@batch $mode($($dispatch)*))),+
                }
            }

            fn local_edits(
                self,
                $source: &str,
                $kind: FileKind,
                $config: &CompiledConfig,
                $parsing: &mut ParseContext<'_>,
                $joined: &mut bool,
                $combine_columns: bool,
            ) -> Result<RuleEdits, FormatError> {
                match self {
                    $(Self::$variant => tex_rules!(@local $mode($($dispatch)*))),+
                }
            }
        }

        impl RuleState {
            fn configured(&$state, rule: TexRule, $kind: FileKind, $config: &CompiledConfig) -> bool {
                let $settings = &$config.config;
                match rule {
                    $(TexRule::$variant => tex_rules!(@gate $($configured)?)),+
                }
            }

            fn enabled(
                &mut $state,
                rule: TexRule,
                $source: &str,
                $config: &CompiledConfig,
                $batch: &crate::edit_plan::LayoutBatch,
            ) -> bool {
                let $settings = &$config.config;
                match rule {
                    $(TexRule::$variant => tex_rules!(@gate $($enabled)?)),+
                }
            }

            fn apply<'s>(
                &mut $state,
                rule: TexRule,
                $source: &'s str,
                $kind: FileKind,
                $config: &CompiledConfig,
                $parsing: &mut ParseContext<'_>,
            ) -> Result<DocumentInput<'s>, FormatError> {
                let result = match rule {
                    $(TexRule::$variant => tex_rules!(
                        @apply (rule, $source, $kind, $config, $parsing) $mode($($dispatch)*)
                    )),+
                };
                result.map(DocumentInput::from)
            }
        }
    };
    (@gate $gate:expr) => { $gate };
    (@gate) => { true };
    (@batch local($batch:expr, $edits:expr $(, $apply:expr)?)) => { $batch };
    (@batch nonlocal($apply:expr)) => { false };
    (@local local($batch:expr, $edits:expr $(, $apply:expr)?)) => { $edits };
    (@local nonlocal($apply:expr)) => {
        unreachable!("nonlocal rule cannot submit to the local layout batch")
    };
    (@apply ($rule:ident, $source:ident, $kind:ident, $config:ident, $parsing:ident)
        local($batch:expr, $edits:expr)) => {
        $rule
            .local_edits($source, $kind, $config, $parsing, &mut false, false)?
            .edits
            .resolve_first_wins()
            .apply_borrowing($source)
    };
    (@apply ($rule:ident, $source:ident, $kind:ident, $config:ident, $parsing:ident)
        local($batch:expr, $edits:expr, $apply:expr)) => { $apply };
    (@apply ($rule:ident, $source:ident, $kind:ident, $config:ident, $parsing:ident)
        nonlocal($apply:expr)) => { $apply };
}

tex_rules! {
    context(self, source, kind, config, parsing, joined, combine_columns, settings, batch);
    Macros("macro-bodies") {
        enabled: syntax::macro_layout_active(source, config),
        dispatch: nonlocal(syntax::format_macro_definitions_with_context(source, config, parsing))
    },
    Math("math") {
        enabled: crate::math_layout::is_active(source, config),
        dispatch: nonlocal(format_math_rule(source, kind, config, parsing))
    },
    TikzWhitespace("tikz-whitespace") {
        configured: (settings.tikz_spacing() || settings.tikz_alignment())
            && matches!(kind, FileKind::Tex | FileKind::Tikz | FileKind::Style | FileKind::Class),
        enabled: [
            r"\tikz", r"\draw", r"\path", r"\fill", r"\filldraw", r"\shade",
            r"\shadedraw", r"\clip", r"\useasboundingbox", r"\node", r"\coordinate",
            r"\matrix", r"\pic", r"\pgfmath", "{tikzpicture}", "{scope}",
            r"\addplot", r"\pgfplotsset", "{axis}",
        ]
        .iter()
        .any(|command| source.contains(command)),
        dispatch: local(true, crate::tikz::spacing_edits(source, kind, config, parsing))
    },
    DiagramOptions("tikzcd-options") {
        configured: settings.tikz_spacing(),
        enabled: source.contains("{tikzcd}") && source.contains(','),
        dispatch: local(true, crate::packages::tikz_diagrams::option_spacing(source, config, parsing))
    },
    InlineOptions("inline-options") {
        configured: settings.arguments.split_commas
            && settings.arguments.mode != crate::argument_layout::ArgumentsMode::Preserve,
        enabled: crate::argument_layout::inline_option_candidates(source, !batch.is_empty()),
        dispatch: local(true, crate::argument_layout::inline_options(source, config, parsing))
    },
    Arguments("arguments") {
        enabled: crate::argument_layout::is_active(source, config),
        dispatch: nonlocal(crate::argument_layout::format_arguments_with_context(source, config, kind, parsing))
    },
    ProseSpaces("prose-spaces") {
        configured: kind == FileKind::Tex
            && settings.wrap.mode == crate::wrap::WrapMode::Preserve
            && settings.whitespace.collapse_spaces,
        enabled: source.contains("  "),
        dispatch: local(true, crate::wrap::prose_spacing(source, config, parsing, false, false))
    },
    Typography("prose-typography") {
        configured: kind == FileKind::Tex
            && (settings.whitespace.pangu || settings.whitespace.normalize_punctuation),
        dispatch: local(false, crate::wrap::prose_spacing(source, config, parsing, true, false))
    },
    OverlaySpacing("beamer-overlay-spacing") {
        configured: settings.alignment.enabled && settings.beamer.enabled,
        enabled: crate::argument_layout::beamer::has_spacing(source),
        dispatch: local(true, crate::argument_layout::beamer::spacing(source, config, parsing))
    },
    Description("description") {
        enabled: crate::description::list_candidates(source, config, batch),
        dispatch: local(true, crate::description::list_edits(source, config, parsing))
    },
    TextBefore("text-before") {
        configured: crate::wrap::is_active(config, crate::wrap::Stage::Before),
        dispatch: nonlocal(crate::wrap::format_text_with_context(
            source,
            config,
            crate::wrap::Stage::Before,
            parsing,
        ))
    },
    Alignment("alignment") {
        configured: settings.alignment.enabled,
        dispatch: local(
            crate::alignment::single_pass_alignment(source, config),
            crate::alignment::indented_edits(source, config, parsing, joined),
            crate::alignment::format_alignment_after_indent(source, kind, config, parsing)
        )
    },
    TextAfter("text-after") {
        configured: crate::wrap::is_active(config, crate::wrap::Stage::After),
        dispatch: nonlocal(crate::wrap::format_text_with_context(
            source,
            config,
            crate::wrap::Stage::After,
            parsing,
        ))
    },
    WhitespaceAfter("whitespace-after") {
        enabled: super::whitespace_cleanup_needed(source, config),
        dispatch: nonlocal({
            return super::clean_whitespace_parsed(source, config, parsing, None);
        })
    },
    Code("code") {
        enabled: {
            let activity = crate::code_layout::activity(source, config);
            self.code_activity = Some(activity);
            activity.active()
        },
        dispatch: nonlocal({
            let output = crate::code_layout::format_code_with_context(
                source,
                kind,
                config,
                parsing,
                self.code_activity.expect("code eligibility checked"),
            )?;
            self.math_recheck = output.math_recheck;
            Ok(output.text)
        })
    },
    MathFinal("math-final") {
        configured: self.changed & Code.bit() != 0 && self.math_recheck,
        enabled: crate::math_layout::is_active(source, config),
        dispatch: nonlocal(format_math_rule(source, kind, config, parsing))
    },
    MacrosFinal("macro-bodies-final") {
        configured: self.changed & (Code.bit() | CLEANUP_INPUTS) != 0,
        dispatch: nonlocal(syntax::format_macro_definitions_with_context(source, config, parsing))
    },
    WhitespaceFinal("whitespace-final") {
        configured: self.changed & Macros.bit() != 0
            || self.code_activity.is_some_and(crate::code_layout::Activity::active),
        enabled: super::whitespace_cleanup_needed(source, config),
        dispatch: nonlocal({
            return super::clean_whitespace_parsed(source, config, parsing, None);
        })
    },
    ColumnSpecs("column-specs") {
        configured: settings.alignment.column_spec != crate::alignment::ColumnSpecLayout::Preserve
            || settings.alignment.rules.values().any(|rule| rule.column_spec.is_some()),
        dispatch: local(true, crate::alignment::preamble_edits(source, config, parsing))
    },
    FlushFields("flush-fields") {
        configured: settings.alignment.enabled && settings.alignment.fills && settings.alignment.fill_commands.iter().any(|name|name=="hfill"),
        enabled: ["flushleft", "flushright"]
            .iter()
            .any(|name| source.contains(name) && super::flush_layout::enabled(config, name)),
        dispatch: local(true, super::flush_layout::collect(source, config, parsing))
    },
    IndexPages("index-pages") {
        configured: settings.whitespace.index_page_spacing,
        enabled: source.contains("{theindex}") && source.contains(','),
        dispatch: local(true, super::structured_lines::index_pages(source, config, parsing))
    },
    Bytefield("bytefield") {
        configured: settings.alignment.enabled,
        enabled: source.contains("{bytefield}") && source.contains(r"\bitbox"),
        dispatch: local(true, super::structured_lines::bytefield(source, config, parsing))
    },
    Tabbing("tabbing") {
        configured: settings.alignment.enabled,
        enabled: source.contains("{tabbing}"),
        dispatch: local(true, super::structured_lines::tabbing(source, config, parsing))
    },
    Glosses("gb4e-glosses") {
        configured: settings.alignment.enabled,
        enabled: source.contains(r"\gll")
            || source.contains(r"\glll")
            || source.contains(r"\exg.")
            || source.contains(r"\ag."),
        dispatch: local(true, crate::packages::gb4e::align(source, config, parsing))
    },
    ExPex("expex-gloss-layers") {
        configured: settings.alignment.enabled,
        enabled: source.contains(r"\begingl") && source.contains(r"\gla"),
        dispatch: local(true, crate::packages::expex::format(source, config, parsing))
    },
    Trees("trees") {
        configured: settings.trees.forest || settings.trees.qtree || settings.trees.dirtree,
        enabled: settings.trees.forest && source.contains("forest")
            || settings.trees.qtree && source.contains(r"\Tree")
            || settings.trees.dirtree && source.contains(r"\dirtree"),
        dispatch: local(true, crate::tree_layout::tree_edits(source, config, parsing))
    },
    PlotCoordinates("pgfplots-coordinate-columns") {
        configured: settings.tikz_alignment(),
        enabled: source.contains(r"\addplot") && source.contains("coordinates"),
        dispatch: local(true, crate::pgfplots_table::coordinate_edits(source, config, parsing))
    },
    PlotTables("pgfplots-tables") {
        configured: settings.plot_tables() != crate::config::PlotTables::Preserve,
        enabled: settings.plot_tables().inline() && source.contains(r"\addplot")
            || settings.plot_tables().named() && source.contains(r"\pgfplotstableread"),
        dispatch: local(true, crate::pgfplots_table::table_edits(source, config, parsing))
    },
    PlotOptions("pgfplots-error-bar-options") {
        configured: settings.tikz.enabled,
        enabled: source.contains(r"\addplot") && source.contains("error bars/")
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
            .any(|environment| source.contains(environment)),
        dispatch: local(true, crate::packages::pgfplots_options::error_bar_option_edits(source, config, parsing))
    },
    EtoolboxExpressions("etoolbox-boolean-expressions") {
        enabled: source.contains(r"\ifboolexpr"),
        dispatch: local(true, crate::packages::etoolbox::expression_edits(source, config, parsing))
    },
    Foreach("foreach-lists") {
        configured: settings.tikz.enabled && settings.tikz.foreach_lists != crate::argument_layout::ForeachListMode::Preserve,
        dispatch: local(true, crate::foreach::list_edits(source, config, parsing))
    },
    RasterItems("raster-items") {
        configured: settings.breaks.enabled && settings.arguments.mode != crate::argument_layout::ArgumentsMode::Preserve,
        enabled: source.contains(r"\tcbitem"),
        dispatch: local(true, crate::argument_layout::tcb_items::collect_edits(source, config, parsing))
    },
    BeamerRows("beamer-rows") {
        configured: settings.alignment.enabled && settings.beamer.enabled,
        enabled: crate::argument_layout::beamer::has_rows(source),
        dispatch: local(true, crate::argument_layout::beamer::collect_edits(source, config, parsing))
    },
    FillFields("fill-fields") {
        configured: settings.alignment.enabled && settings.alignment.fills,
        enabled: super::flush_layout::has_fill(source),
        dispatch: local(true, super::flush_layout::text_rows(source, config, parsing))
    },
    PlotRows("plot-rows") {
        configured: settings.tikz_alignment(),
        enabled: source.contains(r"\addplot") || source.contains(r"\tikzset"),
        dispatch: local(true, crate::argument_layout::plot_rows::collect_edits(source, config, parsing))
    },
    Consecutive("consecutive-arguments") {
        configured: settings.consecutive(),
        dispatch: local(true, {
            let plan =
                crate::argument_layout::consecutive::collect_edits(source, config, parsing)?;
            if combine_columns {
                crate::wrap::comment_edits(source, config, parsing, plan)
            } else {
                Ok(plan)
            }
        })
    },
    Easylist("easylist-lists") {
        configured: settings.breaks.enabled,
        enabled: source.contains(r"\begin{easylist}"),
        dispatch: local(true, crate::easylist::collect_edits(source, config, parsing))
    },
    TrailingComments("trailing-comments") {
        configured: settings.align_comments(),
        dispatch: local(true, {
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
        })
    },
}

use TexRule::{
    Alignment, Arguments, Code, Macros, MacrosFinal, Math, TextAfter, TextBefore, TrailingComments,
    WhitespaceAfter, WhitespaceFinal,
};
const CLEANUP_INPUTS: u64 =
    Math.bit() | Arguments.bit() | TextBefore.bit() | Alignment.bit() | TextAfter.bit();

#[derive(Default)]
struct RuleState {
    changed: u64,
    code_activity: Option<crate::code_layout::Activity>,
    math_recheck: bool,
}

fn format_math_rule<'s>(
    source: &'s str,
    kind: FileKind,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<std::borrow::Cow<'s, str>, FormatError> {
    let formatted = format_math_and_stacks(source, kind, config, parsing)?;
    if config.config.breaks.enabled
        && config.config.tikz.enabled
        && config.config.tikz.paths != crate::argument_layout::ArgumentsMode::Preserve
        && formatted.contains('$')
        && (formatted.contains("\\draw")
            || formatted.contains("\\path")
            || formatted.contains("\\fill")
            || formatted.contains("\\shade")
            || formatted.contains("\\clip"))
        && let std::borrow::Cow::Owned(text) = &formatted
        && let std::borrow::Cow::Owned(output) =
            super::breaks::recheck_tikz_paths(text, kind, config, parsing)?
    {
        return Ok(std::borrow::Cow::Owned(output));
    }
    Ok(formatted)
}

pub(crate) fn format_math_and_stacks<'s>(
    source: &'s str,
    kind: FileKind,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<std::borrow::Cow<'s, str>, FormatError> {
    if config.config.breaks.enabled
        && config.config.math.wrap == crate::math_layout::MathWrap::Break
        && source.contains("substack")
        && let std::borrow::Cow::Owned(text) =
            super::breaks::break_substacks(source, kind, config, parsing)?
    {
        return Ok(
            match crate::math_layout::format_math_with_context(&text, kind, config, parsing)? {
                std::borrow::Cow::Borrowed(_) => std::borrow::Cow::Owned(text),
                std::borrow::Cow::Owned(output) => std::borrow::Cow::Owned(output),
            },
        );
    }
    crate::math_layout::format_math_with_context(source, kind, config, parsing)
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
    let combine_columns = batchable && settings.consecutive() && settings.align_comments();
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
                Code if !batch.requires_snapshot() => !state.enabled(rule, text, config, &batch),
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
        let enabled = configured && state.enabled(rule, text, config, &batch);
        if local && enabled {
            let mut joined = false;
            let proposals =
                rule.local_edits(text, kind, config, parsing, &mut joined, combine_columns);
            let proposals = if !batch.is_empty()
                && proposals
                    .as_ref()
                    .map_or(true, |rule| batch.conflicts(rule))
            {
                flush_batch(&mut batch, text, parsing)?;
                joined = false;
                rule.local_edits(text, kind, config, parsing, &mut joined, combine_columns)?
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
