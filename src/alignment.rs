//! Source-preserving alignment of TeX alignment environments.
//!
//! Delimiters are located once per environment. TeX groups, comments, escaped
//! characters, protected spans, and child environments are opaque to that scan.

use crate::edit_plan::{EditPlan, RuleEdits};
use crate::math_layout::MathWrap;
use crate::parse_context::{ParseContext, ParsedText};
use crate::source_analysis::SourceAnalysis;
use crate::syntax::{BlockKind, Environment, SharedBlock};
use crate::{CompiledConfig, FileKind, FormatError, layout, packages, syntax, trivia, wrap};
use regex::Regex;
use row_scanner::{AlignmentRows, Row};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::cell::OnceCell;
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::sync::{Arc, LazyLock};
use unicode_width::UnicodeWidthStr;

mod adaptive;
#[path = "column_spec.rs"]
mod column_spec;
mod equation_labels;
mod full_span;
mod math_conditions;
mod row_scanner;
mod table_cells;
pub(crate) use equation_labels::{annotation_name, equation_separator_end, flush_markers_enabled};

pub(crate) fn mathtools_display(name: &str) -> bool {
    matches!(
        name.trim_end_matches('*'),
        "align"
            | "alignat"
            | "flalign"
            | "xalignat"
            | "gather"
            | "aligned"
            | "alignedat"
            | "gathered"
            | "split"
    )
}

pub(crate) fn default_longtable_break(config: &CompiledConfig) -> bool {
    config
        .alignment
        .rules
        .get("longtable")
        .is_some_and(|rule| rule.settings.row_break == DEFAULT_ROW_BREAK)
}

pub(crate) fn aligns_annotations(config: &CompiledConfig, name: &str, header: &str) -> bool {
    config.config.alignment.enabled
        && config
            .alignment
            .rules
            .get(name)
            .is_some_and(|rule| rule.features.labels)
        && equation_labels::supports_header(name, header)
}

/// Controls when a literal table preamble is expanded across lines.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ColumnSpecLayout {
    /// Leave line breaks in the column specification untouched.
    #[default]
    Preserve,
    /// Expand a supported multi-column preamble when a line through it exceeds `layout.columns`.
    Auto,
    /// Put each column of a supported multi-column preamble on its own line, regardless of width.
    Expand,
}

pub(crate) use column_spec::{column_declaration, parts as comma_parts, preamble_edits};

const DEFAULT_ENVIRONMENTS: &[&str] = &[
    "tabu",
    "matrix",
    "listabla",
    "align",
    "align*",
    "alignat",
    "alignat*",
    "aligned",
    "alignedat",
    "eqnarray",
    "eqnarray*",
    "bmatrix",
    "Bmatrix",
    "cases",
    "flalign",
    "flalign*",
    "pmatrix",
    "split",
    "vmatrix",
    "Vmatrix",
    "cases*",
    "dcases",
    "dcases*",
    "rcases",
    "rcases*",
    "drcases",
    "drcases*",
    "NiceMatrix",
    "pNiceMatrix",
    "bNiceMatrix",
    "BNiceMatrix",
    "vNiceMatrix",
    "VNiceMatrix",
    "NiceArray",
    "pNiceArray",
    "bNiceArray",
    "BNiceArray",
    "vNiceArray",
    "VNiceArray",
    "NiceArrayWithDelims",
    "pNiceArrayC",
    "bNiceArrayC",
    "BNiceArrayC",
    "vNiceArrayC",
    "VNiceArrayC",
    "NiceArrayCwithDelims",
    "pNiceArrayRC",
    "bNiceArrayRC",
    "BNiceArrayRC",
    "vNiceArrayRC",
    "VNiceArrayRC",
    "NiceArrayRCwithDelims",
    "spreadtab",
    "gathered",
    "smallmatrix",
    "smallmatrix*",
    "matrix*",
    "pmatrix*",
    "bmatrix*",
    "Bmatrix*",
    "vmatrix*",
    "Vmatrix*",
];

const DEFAULT_ROW_BREAK: &str = r"\\\\\*?|\\tabularnewline\*?";

/// Unit used for measuring cell contents and column padding.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Width {
    /// Count extended grapheme clusters, so a wide glyph still counts as one.
    Graphemes,
    /// Count Unicode display columns, so a wide glyph can occupy two columns.
    #[default]
    Display,
}

/// Placement of cell contents or delimiters within an aligned column.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Justification {
    /// Put alignment padding after the text.
    #[default]
    Left,
    /// Put alignment padding before the text.
    Right,
    /// Split padding between both sides, putting any odd extra space after the text.
    Center,
    /// Read horizontal alignment from each literal table column specification.
    Columns,
}

/// Handling of rows with fewer columns than their section.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ShortRows {
    /// Align the cells present even when another row in the section has more columns.
    #[default]
    Align,
    /// Leave a shorter row out of column padding while retaining edits to its children.
    Preserve,
}

/// Controls how wide table rows can break across source lines.
#[derive(Debug, Clone, Copy, Serialize, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum WrapRows {
    /// Disable explicit row folding. Nested tables may still use their default layout.
    #[default]
    Off,
    /// Allow wide rows to break at cell boundaries.
    Cells,
    /// Choose a layout adaptively for eligible tables with standard delimiters.
    Auto,
}

impl<'de> Deserialize<'de> for WrapRows {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Setting {
            Legacy(bool),
            Mode(String),
        }
        match Setting::deserialize(deserializer)? {
            Setting::Legacy(false) => Ok(Self::Off),
            Setting::Legacy(true) => Ok(Self::Cells),
            Setting::Mode(mode) => match mode.as_str() {
                "off" => Ok(Self::Off),
                "cells" => Ok(Self::Cells),
                "auto" => Ok(Self::Auto),
                _ => Err(serde::de::Error::unknown_variant(
                    &mode,
                    &["off", "cells", "auto"],
                )),
            },
        }
    }
}

/// Indentation of nested alignment environments relative to their opening line.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum NestedEnvironmentIndent {
    /// Keep the indentation from the enclosing structure without adding a hanging offset.
    #[default]
    Structural,
    /// Shift subsequent lines of a nested alignment when its opening follows text on the same line.
    Hanging,
}

/// Regular expression engine used to match custom delimiters and row breaks.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum RegexEngine {
    /// Reject patterns that the `regex` engine cannot compile.
    Rust,
    /// Try `regex` first, then try `fancy_regex` for patterns such as lookarounds.
    #[default]
    Enhanced,
}

/// Source layout for Beamer overlays and related declarations.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum BeamerLayout {
    /// Leave Beamer-specific spacing and columns alone.
    Preserve,
    /// Align bodies while keeping command names attached to their overlays.
    #[default]
    Compact,
    /// Give commands and matching overlay actions separate columns.
    Columns,
}

/// Selects which existing row terminators receive alignment padding.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RowTerminators {
    /// Skip alignment padding for row terminators.
    Preserve,
    /// Align terminators except on the last data row.
    ExceptLast,
    /// Align all existing row terminators.
    #[default]
    All,
    /// Align terminators and normalize the gap before trailing content on the same line.
    WithContent,
}
/// Selects where numeric cells can align on their decimal markers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Numbers {
    /// Use ordinary cell justification without decimal alignment.
    Preserve,
    /// Align numbers in table columns that specify a decimal marker.
    Tables,
    /// Align decimal points in eligible numeric matrix columns.
    Matrices,
    /// Enable decimal alignment in both tables and matrices.
    #[default]
    All,
}
/// Controls argument alignment across consecutive command calls.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Consecutive {
    /// Skip alignment across consecutive calls.
    #[default]
    Preserve,
    /// Require adjacent calls to use the same command name.
    SameCommand,
    /// Align only compatible declarations in the selected groups.
    Declarations,
    /// Align compatible calls and declarations even when command names differ.
    All,
}
/// Family of declarations eligible for argument alignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DeclarationGroup {
    /// Classic macro definitions and document command declarations.
    Macros,
    /// Theorem declarations made with `\newtheorem`.
    Theorems,
    /// Length assignments and increments such as `\setlength`.
    Lengths,
    /// Counter assignments and increments such as `\addtocounter`.
    Counters,
    /// Direct assignments to registers such as `\textwidth`.
    Dimensions,
    /// Document metadata such as titles, authors, and dates.
    Metadata,
}
/// Default row and column layout, with optional overrides for individual environments.
#[expect(
    clippy::struct_excessive_bools,
    reason = "These independent options configure separate alignment behaviors in the public config schema."
)]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct AlignmentConfig {
    /// Enable the alignment pass for configured blocks.
    pub enabled: bool,
    /// Align equals signs in eligible key-value lists.
    pub equals: bool,
    /// Select which adjacent command calls can share argument columns.
    pub consecutive: Consecutive,
    /// Declaration families eligible for consecutive alignment.
    pub declaration_groups: Vec<DeclarationGroup>,
    /// Command names recognized as horizontal fills, without the leading backslash.
    pub fill_commands: Vec<String>,
    /// Align explicit horizontal fills in adjacent text rows and list items.
    pub fills: bool,
    /// Measure the final physical line of each cell in this unit when positioning delimiters.
    #[serde(rename = "width-mode")]
    pub width: Width,
    /// Environment names that receive the default alignment settings unless overridden in `rules`.
    pub environments: Vec<String>,
    /// Regular expression identifying the boundary between columns.
    pub delimiter: String,
    /// Regular expression identifying a row terminator.
    pub row_break: String,
    /// Use this capture as the column separator; the default uses the whole match.
    pub delimiter_group: Option<usize>,
    /// Use this capture as the row terminator; the default uses the whole match.
    pub row_break_group: Option<usize>,
    /// Engine policy for delimiter, row-break and measurement-exclusion patterns.
    pub regex_engine: RegexEngine,
    /// Positive backtracking limit for patterns that require the enhanced engine.
    pub backtrack_limit: usize,
    /// Base number of spaces before a column delimiter, in addition to alignment padding.
    pub spaces_before: usize,
    /// Base number of spaces after a column delimiter.
    pub spaces_after: usize,
    /// Gap between the last cell and its row terminator, before any extra alignment padding.
    pub spaces_before_row_break: usize,
    /// Select which row terminators to align.
    pub row_terminators: RowTerminators,
    /// Gap before nonempty same-line content in with-content mode.
    pub spaces_after_row_break: usize,
    /// Incorporate the formatted bodies of nested alignment blocks into their parent.
    pub format_children: bool,
    /// Honor literal `\multicolumn` spans; column-derived justification also recognizes these spans.
    pub multicolumn: bool,
    /// Let a full-width multicolumn row extend past the aligned data columns.
    pub allow_full_span_overflow: bool,
    /// Align decimal markers in numeric table and matrix columns.
    pub numbers: Numbers,
    /// Measure sections independently across recognized boundaries such as `\midrule` or `\endhead`.
    pub by_section: bool,
    /// Indentation policy for an alignment environment nested inside another enabled alignment.
    pub nested_environment_indent: NestedEnvironmentIndent,
    /// Fold wide table rows using `layout.columns`.
    pub wrap_rows: WrapRows,
    /// Line-breaking policy for literal column specifications in supported table headers.
    pub column_spec: ColumnSpecLayout,
    /// How to handle rows with fewer logical columns than the widest row in the section.
    pub short_rows: ShortRows,
    /// Position cell contents within the measured width; `Columns` uses column specifications.
    pub justification: Justification,
    /// Position delimiter text within the measured delimiter width. Only left, right and center are valid.
    pub delimiter_justification: Justification,
    /// Cells matching these regular expressions do not contribute to widths.
    pub dont_measure: Vec<String>,
    /// Exclude all cells of a row from width measurement when a pattern matches its source text.
    pub dont_measure_rows: Vec<String>,
    /// Exclude a cell from width measurement when its trimmed text equals a listed string.
    pub dont_measure_literals: Vec<String>,
    /// Exclude widths tied for largest when measuring each column.
    pub dont_measure_largest: bool,
    /// Overrides keyed by alignment name. A rule can also select a name absent from `environments`.
    pub rules: BTreeMap<String, AlignmentRule>,
}

impl AlignmentConfig {
    fn allows_table_overflow(&self, name: &str) -> bool {
        self.allow_full_span_overflow
            && (self.multicolumn || self.justification == Justification::Columns)
            && packages::tables::is_table(name)
            && !packages::tables::is_tabularray(name)
    }
}

impl Default for AlignmentConfig {
    fn default() -> Self {
        let mut seen = HashSet::new();
        Self {
            enabled: true,
            equals: true,
            consecutive: Consecutive::Preserve,
            declaration_groups: vec![
                DeclarationGroup::Macros,
                DeclarationGroup::Theorems,
                DeclarationGroup::Lengths,
                DeclarationGroup::Counters,
                DeclarationGroup::Dimensions,
                DeclarationGroup::Metadata,
            ],
            fill_commands: ["hfill", "hfil", "dotfill", "hrulefill"]
                .map(String::from)
                .to_vec(),
            fills: true,
            width: Width::Display,
            environments: DEFAULT_ENVIRONMENTS
                .iter()
                .copied()
                .chain(packages::alignment_environments())
                .filter(|name| seen.insert(*name))
                .map(String::from)
                .collect(),
            delimiter: "&".into(),
            row_break: DEFAULT_ROW_BREAK.into(),
            delimiter_group: None,
            row_break_group: None,
            regex_engine: RegexEngine::Enhanced,
            backtrack_limit: 1_000_000,
            spaces_before: 1,
            spaces_after: 1,
            spaces_before_row_break: 1,
            row_terminators: RowTerminators::All,
            spaces_after_row_break: 1,
            format_children: true,
            multicolumn: true,
            allow_full_span_overflow: true,
            numbers: Numbers::All,
            by_section: false,
            nested_environment_indent: NestedEnvironmentIndent::Structural,
            wrap_rows: WrapRows::Off,
            column_spec: ColumnSpecLayout::Preserve,
            short_rows: ShortRows::Align,
            justification: Justification::Columns,
            delimiter_justification: Justification::Left,
            dont_measure: Vec::new(),
            dont_measure_rows: Vec::new(),
            dont_measure_literals: Vec::new(),
            dont_measure_largest: false,
            rules: BTreeMap::new(),
        }
    }
}

/// Partial, per-environment overrides. An entry also enables a custom name.
/// Unset fields inherit the settings for that name. A supplied list replaces the inherited list.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct AlignmentRule {
    /// Include or skip this named block when the global alignment pass is enabled.
    pub enabled: Option<bool>,
    /// Unit for measuring this block's cells and delimiters.
    #[serde(rename = "width-mode")]
    pub width: Option<Width>,
    /// Regular expression matching column separators in this block.
    pub delimiter: Option<String>,
    /// Regular expression matching row terminators in this block.
    pub row_break: Option<String>,
    /// Capture to use as the column separator; group zero selects the whole match.
    pub delimiter_group: Option<usize>,
    /// Capture to use as the row terminator; group zero selects the whole match.
    pub row_break_group: Option<usize>,
    /// Engine policy for this block's separator and measurement-exclusion patterns.
    pub regex_engine: Option<RegexEngine>,
    /// Positive backtracking limit for this block's enhanced regular expressions.
    pub backtrack_limit: Option<usize>,
    /// Base spacing before a column delimiter in this block.
    pub spaces_before: Option<usize>,
    /// Base spacing after a column delimiter in this block.
    pub spaces_after: Option<usize>,
    /// Base spacing between a row's last cell and its terminator.
    pub spaces_before_row_break: Option<usize>,
    /// Override the row terminator alignment policy for this rule.
    pub row_terminators: Option<RowTerminators>,
    /// Gap before same-line content when alignment after the terminator is enabled.
    pub spaces_after_row_break: Option<usize>,
    /// Include edits to nested alignment blocks when rendering this block.
    pub format_children: Option<bool>,
    /// Recognize literal `\multicolumn` spans even when justification is not `Columns`.
    pub multicolumn: Option<bool>,
    /// Override full-width multicolumn overflow for this environment.
    pub allow_full_span_overflow: Option<bool>,
    /// Align decimal markers in supported tables and matrices.
    pub numbers: Option<Numbers>,
    /// Override condition alignment in supported equation environments.
    pub conditions: Option<bool>,
    /// Align trailing annotations when the named environment and its header support equation labels.
    pub labels: Option<bool>,
    /// Restart column-width measurement at recognized table section boundaries.
    pub by_section: Option<bool>,
    /// Indentation policy when this environment is nested within another alignment.
    pub nested_environment_indent: Option<NestedEnvironmentIndent>,
    /// Expand multiple arrows attached to one node in a `tikzcd` environment.
    pub diagram_arrows: Option<crate::argument_layout::ArgumentsMode>,
    /// Fold wide rows at `layout.columns`; an explicit value also overrides automatic nested-table folding.
    pub wrap_rows: Option<WrapRows>,
    /// Control expansion of this environment's literal column preamble.
    pub column_spec: Option<ColumnSpecLayout>,
    /// How to handle rows shorter than their section's logical column count.
    pub short_rows: Option<ShortRows>,
    /// Horizontal placement of cell text within this block's columns.
    pub justification: Option<Justification>,
    /// Horizontal placement of delimiters of different widths; `Columns` is invalid here.
    pub delimiter_justification: Option<Justification>,
    /// Replace the cell-text patterns excluded from width measurement for this block.
    pub dont_measure: Option<Vec<String>>,
    /// Replace the row-source patterns excluded from width measurement for this block.
    pub dont_measure_rows: Option<Vec<String>>,
    /// Replace the exact cell texts excluded from width measurement for this block.
    pub dont_measure_literals: Option<Vec<String>>,
    /// Ignore the largest measured single-cell width in each column, including ties.
    pub dont_measure_largest: Option<bool>,
}

/// Validated matchers shared by environments with the same default settings.
#[derive(Debug)]
pub struct CompiledAlignment {
    rules: BTreeMap<String, Arc<CompiledRule>>,
}

#[derive(Debug)]
struct CompiledRule {
    features: AlignmentFeatures,
    settings: AlignmentConfig,
    delimiter: Matcher,
    row_break: Matcher,
    dont_measure: Vec<Matcher>,
    dont_measure_rows: Vec<Matcher>,
}

#[derive(Debug, Clone, Copy)]
struct AlignmentFeatures {
    labels: bool,
    conditions: bool,
    diagram_arrows: crate::argument_layout::ArgumentsMode,
}

pub(crate) fn compile_for(config: &crate::Config) -> Result<CompiledAlignment, String> {
    let mut compiled = compile_with_features(
        &config.alignment,
        AlignmentFeatures {
            labels: config.math.alignment.labels,
            conditions: config.math.alignment.conditions,
            diagram_arrows: config.tikz.diagram_arrows,
        },
    )?;
    if !config.tikz_alignment() {
        compiled.rules.remove("tikzcd");
    }
    Ok(compiled)
}

/// Compile alignment settings for formatting.
///
/// # Errors
///
/// Returns an error when an alignment rule or its options are invalid.
pub fn compile(config: &AlignmentConfig) -> Result<CompiledAlignment, String> {
    compile_with_features(
        config,
        AlignmentFeatures {
            labels: true,
            conditions: true,
            diagram_arrows: crate::argument_layout::ArgumentsMode::Expand,
        },
    )
}

fn compile_with_features(
    config: &AlignmentConfig,
    defaults: AlignmentFeatures,
) -> Result<CompiledAlignment, String> {
    let mut rules = BTreeMap::new();
    let mut base = config.clone();
    base.environments.clear();
    base.rules.clear();
    let default = Arc::new(compile_rule(base.clone(), "default", defaults)?);
    for name in &config.environments {
        let package_default = packages::tikz_diagrams::default_alignment_delimiter(name);
        if config.delimiter == "&"
            && let Some(delimiter) = package_default
        {
            let mut settings = base.clone();
            settings.delimiter = delimiter.into();
            rules.insert(
                name.clone(),
                Arc::new(compile_rule(settings, name, defaults)?),
            );
        } else {
            rules.insert(name.clone(), Arc::clone(&default));
        }
    }
    // These displays normally have no source-column layout of their own.
    if config.environments == AlignmentConfig::default().environments {
        for name in equation_labels::ADDITIONAL_ENVIRONMENTS {
            rules.insert((*name).into(), Arc::clone(&default));
        }
        for name in ["multline", "multline*"] {
            rules
                .entry(name.into())
                .or_insert_with(|| Arc::clone(&default));
        }
    }
    for (name, rule) in &config.rules {
        if matches!(name.as_str(), "flushleft" | "flushright")
            && rule.enabled == Some(true)
            && rule.delimiter.is_none()
            && rule.row_break.is_none()
            && !config.environments.contains(name)
        {
            continue;
        }
        let mut settings = rules
            .get(name)
            .map_or_else(|| base.clone(), |rule| rule.settings.clone());
        macro_rules! override_value {
            ($($field:ident),+ $(,)?) => {
                $(
                    if let Some(value) = &rule.$field {
                        settings.$field = value.clone();
                    }
                )+
            };
        }
        override_value!(
            enabled,
            width,
            delimiter,
            row_break,
            regex_engine,
            backtrack_limit,
            spaces_before,
            spaces_after,
            spaces_before_row_break,
            row_terminators,
            spaces_after_row_break,
            format_children,
            multicolumn,
            allow_full_span_overflow,
            numbers,
            by_section,
            nested_environment_indent,
            wrap_rows,
            column_spec,
            short_rows,
            justification,
            delimiter_justification,
            dont_measure,
            dont_measure_rows,
            dont_measure_literals,
            dont_measure_largest
        );
        if let Some(group) = rule.delimiter_group {
            settings.delimiter_group = Some(group);
        }
        if let Some(group) = rule.row_break_group {
            settings.row_break_group = Some(group);
        }
        let features = AlignmentFeatures {
            conditions: rule.conditions.unwrap_or(defaults.conditions),
            labels: rule.labels.unwrap_or(defaults.labels),
            diagram_arrows: rule.diagram_arrows.unwrap_or(defaults.diagram_arrows),
        };
        rules.insert(
            name.clone(),
            Arc::new(compile_rule(settings, name, features)?),
        );
    }
    Ok(CompiledAlignment { rules })
}

fn compile_rule(
    settings: AlignmentConfig,
    name: &str,
    features: AlignmentFeatures,
) -> Result<CompiledRule, String> {
    if settings.delimiter_justification == Justification::Columns {
        return Err(format!(
            "alignment {name:?}: delimiter-justification must be left, right, or center"
        ));
    }
    for (key, value) in [
        ("spaces-before", settings.spaces_before),
        ("spaces-after", settings.spaces_after),
        ("spaces-before-row-break", settings.spaces_before_row_break),
        ("spaces-after-row-break", settings.spaces_after_row_break),
    ] {
        if value > 256 {
            return Err(format!("alignment {name:?}: {key} exceeds 256"));
        }
    }
    if settings.backtrack_limit == 0 {
        return Err(format!(
            "alignment {name:?}: backtrack-limit must be positive"
        ));
    }
    let delimiter = compile_pattern(&settings.delimiter, name, "delimiter", &settings, true)?;
    let row_break = compile_pattern(&settings.row_break, name, "row-break", &settings, true)?;
    for (field, group, matcher) in [
        ("delimiter-group", settings.delimiter_group, &delimiter),
        ("row-break-group", settings.row_break_group, &row_break),
    ] {
        if group.is_some_and(|group| group >= matcher.captures_len()) {
            return Err(format!(
                "alignment {name:?}: {field} exceeds available capture groups"
            ));
        }
    }
    let dont_measure = settings
        .dont_measure
        .iter()
        .map(|pattern| compile_pattern(pattern, name, "dont-measure", &settings, false))
        .collect::<Result<_, _>>()?;
    let dont_measure_rows = settings
        .dont_measure_rows
        .iter()
        .map(|pattern| compile_pattern(pattern, name, "dont-measure-rows", &settings, false))
        .collect::<Result<_, _>>()?;
    Ok(CompiledRule {
        features,
        settings,
        delimiter,
        row_break,
        dont_measure,
        dont_measure_rows,
    })
}

fn compile_pattern(
    pattern: &str,
    name: &str,
    field: &str,
    settings: &AlignmentConfig,
    delimiter: bool,
) -> Result<Matcher, String> {
    let regex = match Regex::new(pattern) {
        Ok(regex) => Matcher::Rust(regex),
        Err(error) if settings.regex_engine == RegexEngine::Rust => {
            return Err(format!("alignment {name:?}: {field}: {error}"));
        }
        Err(_) => Matcher::Enhanced(
            fancy_regex::RegexBuilder::new(pattern)
                .backtrack_limit(settings.backtrack_limit)
                .build()
                .map_err(|e| format!("alignment {name:?}: {field}: {e}"))?,
        ),
    };
    if delimiter && regex.is_match("").map_err(|e| e.to_string())? {
        return Err(format!(
            "alignment {name:?}: {field} must consume characters"
        ));
    }
    Ok(regex)
}

#[derive(Debug)]
enum Matcher {
    Rust(Regex),
    Enhanced(fancy_regex::Regex),
}

impl Matcher {
    fn captures_len(&self) -> usize {
        match self {
            Self::Rust(regex) => regex.captures_len(),
            Self::Enhanced(regex) => regex.captures_len(),
        }
    }
    fn is_match(&self, source: &str) -> Result<bool, FormatError> {
        match self {
            Self::Rust(regex) => Ok(regex.is_match(source)),
            Self::Enhanced(regex) => regex
                .is_match(source)
                .map_err(|e| FormatError::Syntax(format!("alignment regex: {e}"))),
        }
    }
    fn find_iter<'r, 's>(&'r self, source: &'s str, group: Option<usize>) -> Matches<'r, 's> {
        match (self, group) {
            (Self::Rust(regex), None) => Matches::Rust(regex.find_iter(source)),
            (Self::Enhanced(regex), None) => Matches::Enhanced(regex.find_iter(source)),
            (Self::Rust(regex), Some(group)) => {
                Matches::RustCapture(regex.captures_iter(source), group)
            }
            (Self::Enhanced(regex), Some(group)) => {
                Matches::EnhancedCapture(regex.captures_iter(source), group)
            }
        }
    }
}

enum Matches<'r, 's> {
    Rust(regex::Matches<'r, 's>),
    Enhanced(fancy_regex::Matches<'r, 's, str>),
    RustCapture(regex::CaptureMatches<'r, 's>, usize),
    EnhancedCapture(fancy_regex::CaptureMatches<'r, 's, str>, usize),
}
impl Iterator for Matches<'_, '_> {
    type Item = Result<Range<usize>, FormatError>;
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Rust(matches) => matches.next().map(|m| Ok(m.range())),
            Self::Enhanced(matches) => matches.next().map(|result| {
                result
                    .map(|m| m.start()..m.end())
                    .map_err(|e| FormatError::Syntax(format!("alignment regex: {e}")))
            }),
            Self::RustCapture(matches, group) => loop {
                let captures = matches.next()?;
                if let Some(matched) = captures.get(*group) {
                    return Some(Ok(matched.range()));
                }
            },
            Self::EnhancedCapture(matches, group) => loop {
                match matches.next()? {
                    Ok(captures) => {
                        if let Some(matched) = captures.get(*group) {
                            return Some(Ok(matched.start()..matched.end()));
                        }
                    }
                    Err(error) => {
                        return Some(Err(FormatError::Syntax(format!(
                            "alignment regex: {error}"
                        ))));
                    }
                }
            },
        }
    }
}

fn any_match(patterns: &[Matcher], source: &str) -> Result<bool, FormatError> {
    for pattern in patterns {
        if pattern.is_match(source)? {
            return Ok(true);
        }
    }
    Ok(false)
}

#[derive(Debug)]
struct Block {
    begin: usize,
    body: Range<usize>,
    end: usize,
    name: String,
    children: Vec<usize>,
    environment: bool,
    markup_indent: Option<String>,
}

/// Format selected alignment environments, retaining their original boundaries.
///
/// # Errors
///
/// Returns an error when parsing or layout planning fails.
pub fn format_alignment(source: &str, config: &CompiledConfig) -> Result<String, FormatError> {
    let mut parsing = ParseContext::new(config);
    format_alignment_with_context(
        source,
        config,
        AlignmentInput::Original,
        &mut parsing,
        &mut false,
    )
    .map(Cow::into_owned)
}

pub(crate) fn format_alignment_after_indent<'s>(
    source: &'s str,
    kind: FileKind,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<Cow<'s, str>, FormatError> {
    let mut text = if config.config.alignment.enabled && repeated_heads::candidate(source) {
        Cow::Owned(repeated_heads::format(source, config, parsing)?)
    } else {
        Cow::Borrowed(source)
    };
    let mut joined = false;
    if text.contains("mqty")
        || text.contains("matrixquantity")
        || text.contains("Matrixstack")
        || text.contains(r"\tabbedVectorstack")
    {
        text = Cow::Owned(command_matrices(&text, config, parsing)?);
    }
    if let Cow::Owned(aligned) = format_alignment_with_context(
        &text,
        config,
        AlignmentInput::Indented,
        parsing,
        &mut joined,
    )? {
        text = Cow::Owned(aligned);
    }
    if joined && let Cow::Owned(aligned) = recheck_joined_cells(&text, kind, config, parsing)? {
        text = Cow::Owned(aligned);
    }
    if let Cow::Owned(formatted) = hanging_nested_alignment_indentation(&text, config, parsing)? {
        text = Cow::Owned(formatted);
    }
    if text.contains(r"\xymatrix") {
        text = Cow::Owned(packages::tikz_diagrams::format_xy_matrices(
            &text, config, parsing,
        )?);
    }
    Ok(text)
}

pub(crate) fn recheck_joined_cells<'s>(
    source: &'s str,
    kind: FileKind,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<Cow<'s, str>, FormatError> {
    let mut text = if crate::math_layout::is_active(source, config) {
        crate::layout::format_math_and_stacks(source, kind, config, parsing)?
    } else {
        Cow::Borrowed(source)
    };
    if let Cow::Owned(aligned) =
        format_alignment_with_context(&text, config, AlignmentInput::Aligned, parsing, &mut false)?
    {
        text = Cow::Owned(aligned);
    }
    Ok(text)
}

pub(crate) fn single_pass_alignment(source: &str, config: &CompiledConfig) -> bool {
    !repeated_heads::candidate(source)
        && ![
            "mqty",
            "matrixquantity",
            "Matrixstack",
            r"\tabbedVectorstack",
            r"\xymatrix",
        ]
        .iter()
        .any(|marker| source.contains(marker))
        && !config.alignment.rules.values().any(|rule| {
            rule.settings.enabled
                && rule.settings.nested_environment_indent == NestedEnvironmentIndent::Hanging
        })
}

pub(crate) fn indented_edits(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
    joined: &mut bool,
) -> Result<RuleEdits, FormatError> {
    alignment_edits(
        source,
        config,
        AlignmentInput::Indented,
        parsing,
        joined,
        None,
    )
}

#[path = "packages/alignment/repeated_heads.rs"]
mod repeated_heads;

fn command_matrices(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<String, FormatError> {
    let parsed = parsing.snapshot(source, true, true)?;
    let analysis = parsed.analysis(&config.config);
    let displays = crate::code_layout::merged(
        parsed
            .blocks
            .as_deref()
            .expect("matrix blocks")
            .iter()
            .filter(|block| packages::math::is_display_block(block))
            .map(|block| block.body.clone())
            .collect(),
    );
    let custom_tabs = source.contains(r"\setstackTAB")
        || source.contains(r"\setstackEOL")
        || source.contains(r"\input")
        || source.contains(r"\include")
        || !config.config.syntax.package_load_events.is_empty();
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut edits = EditPlan::new();
    for token in parsed.protected_tokens() {
        let at = token.span.start;
        let Some((name, end)) = syntax::command_at(source, at) else {
            continue;
        };
        let base = name.trim_end_matches('*');
        let matrix = match base {
            "mqty" | "matrixquantity" | "smqty" | "smallmatrixquantity"
                if analysis
                    .model()
                    .invocation_context_at(at)
                    .has_package("physics") =>
            {
                crate::packages::commands::single_physics_matrix(source, end, token.span.end)
            }
            matrix_name
                if packages::math::tabstack_matrix(matrix_name)
                    && !custom_tabs
                    && analysis
                        .model()
                        .invocation_context_at(at)
                        .has_package("tabstackengine") =>
            {
                layout::signature_argument_ranges(
                    source,
                    end..token.span.end,
                    b"om".iter().copied(),
                )
                .last()
                .filter(|range| {
                    source.as_bytes()[range.start] == b'{' && range.end == token.span.end
                })
                .cloned()
            }
            _ => continue,
        };
        let Some(matrix) = matrix else {
            continue;
        };
        if analysis.declared_commands().contains(base)
            || config.config.syntax.commands.contains_key(base)
            || config
                .config
                .protect
                .commands
                .iter()
                .any(|command| command == base)
            || (!syntax::is_protected(at, &displays) && !source[matrix.clone()].contains('\n'))
        {
            continue;
        }
        if let Some(rendered) = packages::tikz_diagrams::render_matrix(
            source,
            at,
            matrix.clone(),
            base,
            newline,
            config,
        ) && rendered != source[matrix.clone()]
        {
            edits.replace(matrix, rendered);
        }
    }
    edits.apply_ordered(source)
}

fn hanging_nested_alignment_indentation<'s>(
    source: &'s str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<Cow<'s, str>, FormatError> {
    if !config.alignment.rules.values().any(|rule| {
        rule.settings.enabled
            && rule.settings.nested_environment_indent == NestedEnvironmentIndent::Hanging
    }) {
        return Ok(source.into());
    }
    let view = parsing.alignment_view(source, false)?;
    let environments = view.environments;
    // Ranges arrive in closing order. In opening order the furthest prior
    // end answers every containment query, including across disabled wrappers.
    let mut enabled: Vec<_> = environments
        .iter()
        .filter_map(|env| {
            let rule = &config.alignment.rules.get(&env.name)?.settings;
            rule.enabled
                .then_some((env, rule.nested_environment_indent))
        })
        .collect();
    enabled.sort_unstable_by_key(|(env, _)| env.begin.start);
    let mut enclosing_end = 0;
    let mut lines = None;
    let mut shift_events = None;
    for (child, indent) in enabled {
        let nested = child.end.end <= enclosing_end;
        enclosing_end = enclosing_end.max(child.end.end);
        if !nested || indent != NestedEnvironmentIndent::Hanging {
            continue;
        }
        let begin_line = syntax::line_start(source, child.begin.start);
        let prefix = &source[begin_line..child.begin.start];
        if prefix.trim_matches([' ', '\t']).is_empty() {
            continue;
        }
        let shift = wrap::display_width(prefix, 0, config.config.indent.width)
            .saturating_sub(1)
            .min(config.config.indent.maximum.unwrap_or(usize::MAX));
        if shift == 0 {
            continue;
        }
        let end_line = syntax::line_start(source, child.end.start);
        let lines = lines.get_or_insert_with(|| view.parsed.document.lines().collect::<Vec<_>>());
        let shift_events =
            shift_events.get_or_insert_with(|| vec![(0usize, 0usize); lines.len() + 1]);
        let first = lines.partition_point(|(line_start, _)| *line_start <= begin_line);
        let last = lines.partition_point(|(line_start, _)| *line_start <= end_line);
        if first < last {
            shift_events[first].0 = shift_events[first].0.saturating_add(shift);
            shift_events[last].1 = shift_events[last].1.saturating_add(shift);
        }
    }
    let (Some(lines), Some(shift_events)) = (lines, shift_events) else {
        return Ok(source.into());
    };
    if shift_events.iter().all(|&(starts, _)| starts == 0) {
        return Ok(source.into());
    }
    let mut output = String::with_capacity(source.len());
    let mut active_shift = 0usize;
    for (index, &(_, line)) in lines.iter().enumerate() {
        active_shift = active_shift
            .saturating_sub(shift_events[index].1)
            .saturating_add(shift_events[index].0);
        if active_shift == 0 {
            output.push_str(line);
            continue;
        }
        let shift = active_shift;
        let ending = if line.ends_with("\r\n") {
            "\r\n"
        } else if line.ends_with('\n') {
            "\n"
        } else {
            ""
        };
        let body = &line[..line.len() - ending.len()];
        let indent_end = body.len() - body.trim_start_matches([' ', '\t']).len();
        if indent_end == body.len() {
            output.push_str(body);
        } else {
            let indent_width =
                wrap::display_width(&body[..indent_end], 0, config.config.indent.width);
            output.extend(std::iter::repeat_n(' ', indent_width.saturating_add(shift)));
            output.push_str(&body[indent_end..]);
        }
        output.push_str(ending);
    }
    Ok(Cow::Owned(output))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AlignmentInput {
    Original,
    Indented,
    Aligned,
}

fn nest_alignment_blocks(blocks: &mut [Block]) -> Vec<usize> {
    let mut roots = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    for index in 0..blocks.len() {
        while stack
            .last()
            .is_some_and(|&parent| blocks[parent].end <= blocks[index].begin)
        {
            stack.pop();
        }
        if let Some(&parent) = stack.last() {
            if blocks[index].end <= blocks[parent].end {
                blocks[parent].children.push(index);
            } else {
                roots.push(index);
            }
        } else {
            roots.push(index);
        }
        stack.push(index);
    }
    roots
}
struct AlignmentSyntax {
    matrix_command: bool,
    structure_needed: bool,
    has_code_after: bool,
}
impl AlignmentSyntax {
    fn detect(source: &str, config: &CompiledConfig) -> Option<Self> {
        if !config.config.alignment.enabled {
            return None;
        }
        let advanced = !config.config.alignment.rules.is_empty();
        let matrix_command = source.match_indices("\\matrix").any(|(start, _)| {
            !syntax::is_escaped(source, start)
                && syntax::command_at(source, start).is_some_and(|(name, _)| name == "matrix")
        });
        let tikz_matrix = source.contains("\\node") && source.contains("matrix");
        let ctable = source.contains(r"\ctable");
        let markup = source.contains("%*");
        // Ordinary documents without an alignment block need no extra token pass.
        if !advanced
            && !matrix_command
            && !tikz_matrix
            && !ctable
            && !markup
            && config.config.syntax.environment_pattern.is_none()
            && config.config.syntax.environment_aliases.is_empty()
            && config.config.syntax.inferred_environment_aliases.is_empty()
            && config.config.syntax.environment_alias_events.is_empty()
            && !source.match_indices("\\begin").any(|(start, _)| {
                syntax::command_at(source, start)
                    .and_then(|(command, end)| syntax::env_after_command(source, command, end))
                    .is_some_and(|(name, begin, _)| {
                        begin
                            && config
                                .alignment
                                .rules
                                .get(name)
                                .is_some_and(|rule| rule.settings.enabled)
                    })
            })
        {
            return None;
        }
        let has_code_after = source.contains(r"\CodeAfter");
        let structure_needed = advanced
            || matrix_command
            || tikz_matrix
            || ctable
            || source.contains('[')
            || has_code_after;
        Some(Self {
            matrix_command,
            structure_needed,
            has_code_after,
        })
    }
}

struct AlignmentTree<'tree> {
    selected: Option<&'tree dyn Fn(Range<usize>) -> bool>,
    blocks: &'tree [Block],
    roots: &'tree [usize],
    ranges: &'tree [Range<usize>],
    uncovered: &'tree [usize],
    input: AlignmentInput,
}

fn format_alignment_with_context<'s>(
    source: &'s str,
    config: &CompiledConfig,
    input: AlignmentInput,
    parsing: &mut ParseContext<'_>,
    joined_cells: &mut bool,
) -> Result<Cow<'s, str>, FormatError> {
    alignment_edits(source, config, input, parsing, joined_cells, None)?
        .edits
        .apply_borrowing(source)
}

/// Re-measure projected table rows using only contiguous selected rows.
pub(crate) fn selected_table_rows<'s>(
    source: &'s str,
    config: &CompiledConfig,
    selected: &[bool],
) -> Result<Cow<'s, str>, FormatError> {
    let ends: Vec<_> = source
        .split_inclusive('\n')
        .scan(0, |end, line| {
            *end += line.len();
            Some(*end)
        })
        .collect();
    let row_selected = |span: Range<usize>| {
        let first = ends.partition_point(|&end| end <= span.start);
        let last = ends.partition_point(|&end| end < span.end);
        selected
            .get(first..=last)
            .is_some_and(|lines| lines.iter().all(|&line| line))
    };
    alignment_edits(
        source,
        config,
        AlignmentInput::Aligned,
        &mut ParseContext::new(config),
        &mut false,
        Some(&row_selected),
    )?
    .edits
    .apply_borrowing(source)
}

fn alignment_edits(
    source: &str,
    config: &CompiledConfig,
    input: AlignmentInput,
    parsing: &mut ParseContext<'_>,
    joined_cells: &mut bool,
    selected: Option<&dyn Fn(Range<usize>) -> bool>,
) -> Result<RuleEdits, FormatError> {
    let Some(syntax) = AlignmentSyntax::detect(source, config) else {
        return Ok(RuleEdits::default());
    };
    let view = parsing.alignment_view(source, syntax.structure_needed)?;
    let parsed = view.parsed;
    let environments = view.environments;
    let doc =
        AlignmentDocument::from_parsed(source, config, parsed, environments, syntax.has_code_after);
    let (mut blocks, all_environment_ranges) = doc.blocks(parsed, environments, &syntax)?;
    if blocks.is_empty() {
        return Ok(RuleEdits::default());
    }
    let uncovered_environment = next_uncovered_ranges(&all_environment_ranges);
    let roots = nest_alignment_blocks(&mut blocks);
    let mut rendered = vec![Vec::new(); blocks.len()];
    let tree = AlignmentTree {
        blocks: &blocks,
        roots: &roots,
        ranges: &all_environment_ranges,
        uncovered: &uncovered_environment,
        input,
        selected,
    };
    for index in (0..blocks.len()).rev() {
        let children = match blocks[index].children.as_slice() {
            [child] => std::mem::take(&mut rendered[*child]),
            children => children
                .iter()
                .flat_map(|&child| std::mem::take(&mut rendered[child]))
                .collect(),
        };
        rendered[index] = doc.render(&tree, index, children, joined_cells)?;
    }
    let mut result = RuleEdits {
        reads: doc.declared_column_types.reads,
        ..RuleEdits::default()
    };
    let mut cursor = 0;
    for root in roots {
        let block = &blocks[root];
        let start = source[..block.begin].rfind('\n').map_or(0, |at| at + 1);
        result.reads.push(start..block.end);
        let body = blocks[root].body.clone();
        if body.start < cursor {
            continue;
        }
        cursor = body.end;
        for (range, replacement) in std::mem::take(&mut rendered[root]) {
            if !*joined_cells
                && input == AlignmentInput::Indented
                && config.config.breaks.enabled
                && config.config.math.wrap == crate::math_layout::MathWrap::Break
                && replacement.contains(r"\substack")
                && source[range.clone()] != replacement
            {
                *joined_cells = true;
            }
            result.edits.replace(range, replacement);
        }
    }
    Ok(result)
}

fn data_ends(
    source: &str,
    parsed: &ParsedText,
    config: &CompiledConfig,
    analysis: &SourceAnalysis,
    has_code_after: bool,
) -> HashMap<usize, usize> {
    let mut data_ends = HashMap::new();
    if has_code_after {
        let structure = parsed.blocks.as_deref().expect("parsed structure");
        for (marker, parent) in
            packages::tables::code_after_markers(structure, &config.config, analysis)
        {
            let pos = structure[marker].begin.start;
            let line = source[..pos].rfind('\n').map_or(0, |i| i + 1);
            let end = if source[line..pos].trim_matches([' ', '\t']).is_empty() {
                line
            } else {
                pos
            };
            data_ends
                .entry(structure[parent].begin.start)
                .or_insert(end);
        }
    }
    data_ends
}

fn data_starts(
    source: &str,
    parsed: &ParsedText,
    config: &CompiledConfig,
    analysis: &SourceAnalysis,
) -> HashMap<usize, usize> {
    let Some(structure) = parsed.blocks.as_deref() else {
        return HashMap::new();
    };
    if !source.contains(r"\CodeBefore") || !source.contains(r"\Body") {
        return HashMap::new();
    }
    packages::tables::code_before_body_markers(source, structure, &config.config, analysis)
        .into_iter()
        .map(|(parent, start)| (structure[parent].begin.start, start))
        .collect()
}

impl<'document> AlignmentDocument<'document> {
    fn from_parsed(
        source: &'document str,
        config: &'document CompiledConfig,
        parsed: &'document ParsedText,
        environments: &[Environment],
        has_code_after: bool,
    ) -> Self {
        let protected = &parsed.protected;
        let analysis = parsed.analysis(&config.config);
        let cached_tokens = parsed.tokens.as_deref().expect("parsed tokens");
        let column_declarations = !config.config.syntax.column_import_events.is_empty()
            || source.contains("columntype")
            || source.contains(r"\New")
            || source.contains(r"\SetTblr");
        let declared_column_types = if column_declarations
            && config.alignment.rules.iter().any(|(name, rule)| {
                rule.settings.justification == Justification::Columns
                    || rule.settings.allows_table_overflow(name)
            }) {
            column_spec::declared_types(source, cached_tokens, config)
        } else {
            column_spec::TypeHistory::default()
        };
        let known_package_environment = packages::is_alignment_environment;
        let check_declarations = environments.iter().any(|environment| {
            known_package_environment(&environment.name)
                || equation_labels::environment(&environment.name)
                    && config
                        .alignment
                        .rules
                        .get(&environment.name)
                        .is_some_and(|r| r.features.labels)
        });
        let declared_ray_commands = if environments
            .iter()
            .any(|environment| packages::tables::is_tabularray(&environment.name))
        {
            analysis
                .declared_commands()
                .iter()
                .any(|name| column_spec::TABULARRAY_STYLE_COMMANDS.contains(&name.as_str()))
                || column_spec::TABULARRAY_STYLE_COMMANDS
                    .iter()
                    .any(|name| config.config.syntax.commands.contains_key(*name))
        } else {
            false
        };
        let data_ends = data_ends(source, parsed, config, &analysis, has_code_after);
        let data_starts = data_starts(source, parsed, config, &analysis);
        Self {
            source,
            config,
            analysis,
            protected,
            check_declarations,
            declared_ray_commands,
            declared_column_types,
            data_ends,
            data_starts,
            fold_newline: OnceCell::new(),
        }
    }
}

struct AlignmentDocument<'document> {
    source: &'document str,
    config: &'document CompiledConfig,
    analysis: SourceAnalysis<'document>,
    protected: &'document [Range<usize>],
    check_declarations: bool,
    declared_ray_commands: bool,
    declared_column_types: column_spec::TypeHistory,
    data_ends: HashMap<usize, usize>,
    data_starts: HashMap<usize, usize>,
    fold_newline: OnceCell<&'static str>,
}
impl AlignmentDocument<'_> {
    fn declared_default(&self, name: &str) -> bool {
        self.check_declarations && self.analysis.declared_environments().contains(name)
    }
    fn newline(&self) -> &'static str {
        self.fold_newline.get_or_init(|| {
            if self.source.contains("\r\n") {
                "\r\n"
            } else {
                "\n"
            }
        })
    }

    fn environment_blocks(&self, environments: &[Environment]) -> Vec<Block> {
        let Self {
            source,
            config,
            protected,
            analysis,
            ..
        } = self;
        environments
            .iter()
            .filter(|environment| {
                config
                    .alignment
                    .rules
                    .get(&environment.name)
                    .is_some_and(|r| r.settings.enabled)
                    && !syntax::is_protected(environment.begin.start, protected)
                    && (!packages::is_alignment_environment(&environment.name)
                        || !self.declared_default(&environment.name)
                        || config
                            .config
                            .alignment
                            .rules
                            .contains_key(&environment.name))
                    && (environment.name != "deptext"
                        || config.config.alignment.rules.contains_key("deptext")
                        || config.config.alignment.delimiter != "&"
                        || packages::tikz_diagrams::default_separator_safe(
                            &source[environment.body.start
                                ..layout::environment_header_end(
                                    source,
                                    environment.body.clone(),
                                    &environment.name,
                                    &config.config,
                                    analysis,
                                )],
                        ))
            })
            .map(|environment| Block {
                begin: environment.begin.start,
                body: environment.body.clone(),
                end: environment.end.end,
                name: environment.name.clone(),
                children: Vec::new(),
                environment: true,
                markup_indent: None,
            })
            .collect()
    }

    fn collect_matrices(
        &self,
        parsed: &ParsedText,
        structural: &[SharedBlock],
        matrix_command: bool,
        blocks: &mut Vec<Block>,
        all_environment_ranges: &mut Vec<Range<usize>>,
    ) {
        let Self {
            config,
            source,
            analysis,
            ..
        } = self;
        let matrix_enabled = config.config.tikz_alignment()
            && config
                .alignment
                .rules
                .get("matrix")
                .is_some_and(|rule| rule.settings.enabled);
        let explicit_matrix = config.config.alignment.rules.contains_key("matrix");
        let matrix_redefined = !explicit_matrix
            && matrix_command
            && (config.config.syntax.commands.contains_key("matrix")
                || analysis.declared_commands().contains("matrix"));
        if matrix_command && !matrix_redefined {
            for token in parsed.commands() {
                if &source[token.span.clone()] != "\\matrix" {
                    continue;
                }
                let Some((body, end)) = matrix_command_body(source, token.span.end) else {
                    continue;
                };
                all_environment_ranges.push(token.span.start..end);
                if body.is_empty() || !matrix_enabled {
                    continue;
                }
                blocks.push(Block {
                    begin: token.span.start,
                    body,
                    end,
                    name: "matrix".into(),
                    children: Vec::new(),
                    environment: false,
                    markup_indent: None,
                });
            }
        }
        for block in structural
            .iter()
            .filter(|block| block.kind == BlockKind::TikzPath && block.name == "tikz-matrix-body")
        {
            all_environment_ranges.push(block.begin.start..block.end.end);
            if !block.body.is_empty() && matrix_enabled {
                blocks.push(Block {
                    begin: block.begin.start,
                    body: block.body.clone(),
                    end: block.end.end,
                    name: "matrix".into(),
                    children: Vec::new(),
                    environment: false,
                    markup_indent: None,
                });
            }
        }
    }

    fn collect_configured_blocks(
        &self,
        structural: &[SharedBlock],
        blocks: &mut Vec<Block>,
        all_environment_ranges: &mut Vec<Range<usize>>,
    ) {
        let Self {
            config, protected, ..
        } = self;
        let mut seen_blocks: HashSet<_> = blocks
            .iter()
            .map(|block| (block.name.clone(), block.body.start, block.body.end))
            .collect();
        for block in structural {
            if matches!(
                block.kind,
                BlockKind::MandatoryArgument | BlockKind::OptionalArgument
            ) && block.parent.is_some_and(|parent| {
                structural[parent].kind == BlockKind::Command && structural[parent].name == "matrix"
            }) {
                // The dedicated command parser selects the matrix body.
                // Options and following groups never become matrix cells.
                continue;
            }
            let allowed = matches!(
                block.kind,
                BlockKind::Special | BlockKind::NamedGroup | BlockKind::KeyValue
            ) || matches!(
                block.kind,
                BlockKind::MandatoryArgument | BlockKind::OptionalArgument
            ) && block.parent.is_some_and(|parent| {
                matches!(
                    structural[parent].kind,
                    BlockKind::Command | BlockKind::Heading
                )
            });
            if !allowed
                || block.body.is_empty()
                || syntax::is_protected(block.begin.start, protected)
            {
                continue;
            }
            let name: &str = if config
                .config
                .alignment
                .rules
                .contains_key(block.name.as_str())
            {
                &block.name
            } else {
                block.name.trim_end_matches('*')
            };
            if !config.config.alignment.rules.contains_key(name)
                || !config
                    .alignment
                    .rules
                    .get(name)
                    .is_some_and(|r| r.settings.enabled)
            {
                continue;
            }
            if !seen_blocks.insert((name.to_owned(), block.body.start, block.body.end)) {
                continue;
            }
            all_environment_ranges.push(block.begin.start..block.end.end);
            blocks.push(Block {
                begin: block.begin.start,
                body: block.body.clone(),
                end: block.end.end,
                name: name.into(),
                children: Vec::new(),
                environment: false,
                markup_indent: None,
            });
        }
    }

    fn split_expression(
        &self,
        argument: &SharedBlock,
        command: &SharedBlock,
        blocks: &[SharedBlock],
    ) -> bool {
        let Some(parent) = command.parent.map(|index| &blocks[index]) else {
            return false;
        };
        let name = command.name.trim_end_matches('*');
        let syntax = &self.config.config.syntax;
        if parent.kind == BlockKind::Environment
            && matches!(
                parent.name.as_ref(),
                "align" | "align*" | "aligned" | "gathered"
            )
            && self.source[command.begin.clone()].starts_with(r"\\")
            && layout::bracketed_formula(
                self.source,
                command.begin.end,
                argument.begin.start,
                argument.end.end,
                parent.body.end,
            )
        {
            return true;
        }
        parent.kind == BlockKind::Environment
            && parent.name.as_ref() == "split"
            && !self.declared_default("split")
            && !syntax.environment_arguments.contains_key("split")
            && self.source[command.begin.end..argument.begin.start]
                .trim()
                .is_empty()
            && !self.source[argument.end.end..]
                .trim_start()
                .starts_with('{')
            && !syntax.commands.contains_key(name)
            && !self.analysis.declared_commands().contains(name)
            && crate::math_layout::command_signature(name).is_none()
            && self.source[argument.body.clone()]
                .match_indices('&')
                .any(|(offset, _)| {
                    let at = argument.body.start + offset;
                    !syntax::is_escaped(self.source, at)
                        && self.source[at + 1..argument.body.end]
                            .trim_start()
                            .starts_with(['+', '-'])
                })
    }

    fn blocks(
        &self,
        parsed: &ParsedText,
        environments: &[Environment],
        syntax: &AlignmentSyntax,
    ) -> Result<(Vec<Block>, Vec<Range<usize>>), FormatError> {
        let Self {
            source,
            config,
            protected,
            ..
        } = self;
        let mut all_environment_ranges = environments
            .iter()
            .map(|e| e.begin.start..e.end.end)
            .collect::<Vec<_>>();
        let mut blocks = self.environment_blocks(environments);
        if source.contains(r"\ctable")
            && config
                .alignment
                .rules
                .get("tabular")
                .is_some_and(|rule| rule.settings.enabled)
        {
            for token in parsed.commands() {
                if &source[token.span.clone()] != r"\ctable"
                    || syntax::is_protected(token.span.start, protected)
                    || !packages::tables::ctable_available(
                        token.span.start,
                        &config.config,
                        &self.analysis,
                    )
                {
                    continue;
                }
                let Some(arguments) = packages::tables::ctable_arguments(source, token.span.end)
                else {
                    continue;
                };
                let body = arguments.last().expect("three required arguments");
                all_environment_ranges.push(token.span.start..body.end);
                blocks.push(Block {
                    begin: token.span.start,
                    body: body.start + 1..body.end - 1,
                    end: body.end,
                    name: "tabular".into(),
                    children: Vec::new(),
                    environment: false,
                    markup_indent: None,
                });
            }
        }
        if syntax.structure_needed {
            let structural = parsed.blocks.as_deref().expect("parsed structure");
            // A bracket argument belongs to its command. Parent alignments must
            // not see its column/row tokens; nested environments still receive
            // their own alignment blocks and format independently.
            for block in structural.iter().filter(|block| {
                block.kind == BlockKind::OptionalArgument
                    && block.parent.is_some_and(|parent| {
                        let owner = &structural[parent];
                        matches!(owner.kind, BlockKind::Command | BlockKind::Heading)
                            && !self.split_expression(block, owner, structural)
                    })
            }) {
                all_environment_ranges.push(block.begin.start..block.end.end);
            }
            self.collect_matrices(
                parsed,
                structural,
                syntax.matrix_command,
                &mut blocks,
                &mut all_environment_ranges,
            );
            if !config.config.alignment.rules.is_empty() {
                self.collect_configured_blocks(
                    structural,
                    &mut blocks,
                    &mut all_environment_ranges,
                );
            }
        }
        if source.contains("%*") {
            for block in markup_blocks(source, config, protected)? {
                all_environment_ranges.push(block.begin..block.end);
                blocks.push(block);
            }
        }
        all_environment_ranges.sort_by_key(|r| (r.start, Reverse(r.end)));
        blocks.sort_by_key(|b| (b.begin, Reverse(b.end)));
        Ok((blocks, all_environment_ranges))
    }

    fn diagram_rule(
        &self,
        block: &Block,
        rule: &CompiledRule,
        content_start: usize,
    ) -> Result<Option<CompiledRule>, FormatError> {
        let Self { source, config, .. } = self;
        let diagram_separator = (block.name == "tikzcd"
            && rule.settings.delimiter == "&"
            && config
                .config
                .alignment
                .rules
                .get("tikzcd")
                .is_none_or(|rule| rule.delimiter.is_none()))
        .then(|| {
            packages::tikz_diagrams::diagram_separator(&source[block.body.start..content_start])
        })
        .flatten();
        Ok(if let Some(separator) = diagram_separator {
            let mut settings = rule.settings.clone();
            settings.delimiter = regex::escape(separator);
            Some(compile_rule(settings, "tikzcd", rule.features).map_err(FormatError::Syntax)?)
        } else {
            None
        })
    }

    fn math_cells<'a>(
        &'a self,
        block: &Block,
        blocks: &[Block],
        rule: &CompiledRule,
        opaque: &'a [Range<usize>],
    ) -> Option<MathCells<'a>> {
        let Self {
            config, analysis, ..
        } = self;
        let name = block.name.trim_end_matches('*');
        let formula = packages::math::display_environment(&block.name)
            || matches!(
                name,
                "aligned" | "alignedat" | "split" | "gathered" | "multlined"
            );
        let grid = crate::config::matrix_environment(&block.name)
            || matches!(name, "cases" | "dcases" | "rcases" | "drcases")
            || name == "array"
                && column_spec::equation_header_argument(
                    &self.source[block.body.start..self.content_start(block)],
                )
                .is_some_and(|spec| {
                    !spec.is_empty() && spec.bytes().all(|ch| b"lcr| ".contains(&ch))
                });
        (block.environment
            && (formula || grid)
            && (name == "align" || !config.config.alignment.rules.contains_key(&block.name))
            && self.standard_math_environment(block)
            && !block.children.iter().any(|&index| {
                matches!(
                    blocks[index].name.as_str(),
                    "aligned" | "alignedat" | "split"
                )
            })
            && config.config.math.enabled
            && config.config.math.wrap != MathWrap::Preserve
            && !self.declared_default(&block.name)
            && !config
                .config
                .syntax
                .environment_arguments
                .contains_key(&block.name)
            && rule.settings.delimiter == "&"
            && rule.settings.row_break == DEFAULT_ROW_BREAK)
            .then(|| MathCells {
                align_pairs: matches!(name, "align" | "aligned" | "alignedat"),
                first_column_only: block.name.ends_with("cases*"),
                config,
                opaque,
                analysis,
                columns: config.config.math_columns(),
                newline: self.newline(),
            })
    }

    fn standard_math_environment(&self, block: &Block) -> bool {
        let grammar = &self.config.config.syntax;
        !self.analysis.declared_environments().contains(&block.name)
            && !self.analysis.declared_commands().contains(&block.name)
            && !self
                .analysis
                .declared_commands()
                .contains(&format!("end{}", block.name))
            && !grammar.commands.contains_key(&block.name)
            && !grammar.commands.contains_key(&format!("end{}", block.name))
            && !grammar.environment_aliases.contains_key(&block.name)
            && !self
                .config
                .config
                .protect
                .environments
                .contains(&block.name)
            && (!matches!(block.name.as_str(), "aligned" | "alignedat" | "gathered")
                || self.literal_math_header(block))
    }

    fn literal_math_header(&self, block: &Block) -> bool {
        let header = self.source[block.body.start..self.content_start(block)].trim();
        let rest = if let Some(option) = header.strip_prefix('[') {
            let Some((position, rest)) = option.split_once(']') else {
                return false;
            };
            if !matches!(position.trim(), "t" | "c" | "b") {
                return false;
            }
            rest.trim()
        } else {
            header
        };
        if block.name == "alignedat" {
            rest.strip_prefix('{')
                .and_then(|rest| rest.strip_suffix('}'))
                .map(str::trim)
                .is_some_and(|pairs| {
                    !pairs.is_empty()
                        && pairs.bytes().all(|byte| byte.is_ascii_digit())
                        && pairs.bytes().any(|byte| byte != b'0')
                })
        } else {
            rest.is_empty()
        }
    }

    fn label_layout<'a>(
        &self,
        block: &Block,
        rule: &CompiledRule,
        content_start: usize,
        opaque: &'a [Range<usize>],
        math_cells: Option<&MathCells>,
    ) -> Option<equation_labels::Layout<'a>> {
        let Self {
            source,
            config,
            analysis,
            ..
        } = self;
        (rule.features.labels
            && block.environment
            && equation_labels::supports_header(
                &block.name,
                &source[block.body.start..content_start],
            )
            && !self.declared_default(&block.name)
            && !config
                .config
                .syntax
                .environment_arguments
                .contains_key(&block.name))
        .then(|| {
            equation_labels::Layout::new(
                &source[content_start..block.body.end],
                math_cells
                    .as_ref()
                    .map_or_else(|| config.config.math_columns(), |math| math.columns),
                opaque,
                |name| {
                    config.config.syntax.commands.contains_key(name)
                        || analysis.declared_commands().contains(name)
                },
            )
        })
        .flatten()
    }

    fn join_label_rows(
        &self,
        block: &Block,
        content_start: usize,
        opaque: &[Range<usize>],
        math_cells: Option<&MathCells>,
        mut children: BodyEdits,
        joined_cells: &mut bool,
    ) -> Result<BodyEdits, FormatError> {
        let Self {
            source,
            config,
            analysis,
            ..
        } = self;
        let mut joins = Vec::new();
        if config.config.math.enabled
            && config.config.math.wrap != MathWrap::Preserve
            && !analysis.declared_environments().contains(&block.name)
            && !config
                .config
                .syntax
                .environment_arguments
                .contains_key(&block.name)
            && (math_cells.is_some()
                || !packages::math::core_environment(&block.name)
                    && source[content_start..block.body.end].contains(r"\\"))
        {
            let rows = row_scanner::split_rows(
                source,
                content_start..block.body.end,
                &config.alignment.rules[&block.name],
                opaque,
                &block.name,
                false,
                true,
            )?;
            if math_cells.is_some() || rows.iter().any(|row| !row.tail.is_empty()) {
                for row in rows.iter().filter(|row| !row.standalone) {
                    for cell in row.cells {
                        let raw = &source[cell.clone()];
                        let trimmed = raw.trim_matches([' ', '\t', '\r', '\n']);
                        if trimmed.is_empty()
                            || math_cells.is_none() && !trimmed.contains('\n')
                            || analysis.model().document().translation_in(cell.clone())
                            || syntax::overlaps(cell, opaque)
                            || contains_comment(source, cell.clone(), opaque)
                        {
                            continue;
                        }
                        let start = cell.start + raw.len()
                            - raw.trim_start_matches([' ', '\t', '\r', '\n']).len();
                        let mut text = crate::math_join::flatten_cell(
                            trimmed,
                            !config.config.math.spacing,
                            true,
                        );
                        if let Some(math) = math_cells
                            && config.config.math.wrap == MathWrap::Break
                            && row.cells.len() == 1
                        {
                            let prefix = &source[syntax::line_start(source, start)..start];
                            let indent = trailing_indent_width(prefix, config.config.indent.width);
                            let formula = text.as_deref().unwrap_or(trimmed);
                            if prefix.trim().is_empty()
                                && !formula.contains('\n')
                                && indent + formula.width() + row.terminator_length > math.columns
                            {
                                text = crate::math_layout::break_alignment_cell(
                                    formula,
                                    config,
                                    analysis.declared_commands(),
                                    indent,
                                    math.columns,
                                    row.terminator_length,
                                    math.newline,
                                );
                            }
                        }
                        if let Some(joined) = text.filter(|text| text != trimmed) {
                            joins.push((start..start + trimmed.len(), joined));
                            *joined_cells |= trimmed.contains('\n');
                        }
                    }
                }
            }
        }
        children.extend(joins);
        children.sort_unstable_by_key(|(range, _)| range.start);
        Ok(children)
    }

    fn row_fold(
        &self,
        block: &Block,
        rule: &CompiledRule,
        blocks: &[Block],
        math_cells: Option<&MathCells>,
    ) -> Option<RowFold> {
        let Self {
            source,
            config,
            analysis,
            ..
        } = self;
        let diagram_arrows = block.name == "tikzcd"
            && config.config.tikz_alignment()
            && rule.features.diagram_arrows != crate::argument_layout::ArgumentsMode::Preserve
            && !self.declared_default(&block.name)
            && !config
                .config
                .syntax
                .environment_arguments
                .contains_key(&block.name)
            && !["arrow", "ar"]
                .iter()
                .any(|n| config.config.syntax.commands.contains_key(*n));
        let nested_table = block.environment
            && rule.settings.format_children
            && packages::tables::is_table(&block.name)
            && block
                .children
                .iter()
                .any(|&child| blocks[child].environment);
        let row_wrap_override = config
            .config
            .alignment
            .rules
            .get(&block.name)
            .and_then(|rule| rule.wrap_rows);
        let mode = rule.settings.wrap_rows;
        let nested_default = nested_table && row_wrap_override.is_none() && mode == WrapRows::Off;
        let adaptive = mode == WrapRows::Auto
            && rule.settings.delimiter == "&"
            && rule.settings.row_break == DEFAULT_ROW_BREAK
            && (packages::tables::is_box(&block.name)
                || row_wrap_override.is_some() && !syntax::math_environment(&block.name));
        let row_limit = (block.environment
            && !self.declared_default(&block.name)
            && (adaptive || nested_default || mode == WrapRows::Cells))
            .then_some(config.config.layout.columns)
            .or_else(|| diagram_arrows.then_some(usize::MAX));
        row_limit
            .or_else(|| math_cells.as_ref().map(|math| math.columns))
            .map(|limit| RowFold {
                natural_terminator: nested_default,
                adaptive,
                table_math: if nested_table
                    && config.config.math.enabled
                    && config.config.math.wrap == MathWrap::Break
                    && config.config.math.break_priority.is_empty()
                {
                    if !self.declared_default("matrix")
                        && !analysis.declared_commands().contains("parbox")
                        && !config.config.syntax.commands.contains_key("parbox")
                        && !config
                            .config
                            .syntax
                            .environment_arguments
                            .contains_key("matrix")
                        && !config.config.alignment.rules.contains_key("matrix")
                        && config
                            .config
                            .alignment
                            .environments
                            .iter()
                            .any(|env| env == "matrix")
                    {
                        TableMath::CompactMatrices
                    } else {
                        TableMath::Ordinary
                    }
                } else {
                    TableMath::Disabled
                },
                fold_at_width: row_limit.is_some(),
                diagram_limit: diagram_arrows.then(|| {
                    if rule.features.diagram_arrows == crate::argument_layout::ArgumentsMode::Auto {
                        config.config.tikz_columns()
                    } else {
                        0
                    }
                }),
                limit,
                environment_indent: source[..block.begin]
                    .rsplit('\n')
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take_while(|c| matches!(c, ' ' | '\t'))
                    .collect(),
                unit: config.config.indent.unit("environment", &block.name),
                newline: self.newline(),
            })
    }

    fn columns(
        &self,
        block: &Block,
        rule: &CompiledRule,
        content_start: usize,
        declared_column_types: &column_spec::DeclaredTypes,
    ) -> Option<column_spec::TableSpec> {
        let Self {
            source,
            config,
            declared_ray_commands,
            ..
        } = self;
        if (rule.settings.justification == Justification::Columns
            || rule.settings.allows_table_overflow(&block.name))
            && block.environment
            && !self.declared_default(&block.name)
            && !config
                .config
                .syntax
                .environment_arguments
                .contains_key(&block.name)
            && (!packages::tables::is_tabularray(&block.name) || !*declared_ray_commands)
        {
            column_spec::for_environment(
                &block.name,
                &source[block.body.start..content_start],
                declared_column_types,
            )
        } else {
            None
        }
    }
    fn content_start(&self, block: &Block) -> usize {
        let Self {
            source,
            config,
            analysis,
            ..
        } = self;
        if block.environment {
            layout::environment_header_end(
                source,
                block.body.clone(),
                &block.name,
                &config.config,
                analysis,
            )
        } else {
            block.body.start
        }
    }
    fn supports_intertext(&self, block: &Block) -> bool {
        block.environment
            && !self.declared_default(&block.name)
            && matches!(
                block.name.trim_end_matches('*'),
                "align" | "alignat" | "flalign" | "xalignat"
            )
            && !self.analysis.declared_commands().contains("intertext")
            && !self.analysis.declared_commands().contains("shortintertext")
    }
    #[expect(
        clippy::too_many_lines,
        reason = "Recursive rendering applies node-specific alignment rules in one traversal."
    )]
    fn render(
        &self,
        tree: &AlignmentTree,
        index: usize,
        children: BodyEdits,
        joined_cells: &mut bool,
    ) -> Result<BodyEdits, FormatError> {
        let Self {
            source,
            config,
            protected,
            declared_column_types,
            data_ends,
            data_starts,
            ..
        } = self;
        let blocks = tree.blocks;
        let block = &blocks[index];
        if tree.selected.is_some()
            && !(block.environment && packages::tables::is_table(&block.name))
        {
            return Ok(children);
        }
        let declared_column_types = declared_column_types.at(block.begin);
        let rule = &config.alignment.rules[&block.name];
        let ctable = !block.environment
            && syntax::command_at(source, block.begin).is_some_and(|(name, _)| name == "ctable");
        let ctable_rule = if ctable && rule.settings.row_break == DEFAULT_ROW_BREAK {
            let mut settings = rule.settings.clone();
            settings.row_break = r"\\\\\*?|\\tabularnewline\*?|\\(?:NN|ML|LL)\b".into();
            Some(compile_rule(settings, "ctable", rule.features).map_err(FormatError::Syntax)?)
        } else {
            None
        };
        let rule = ctable_rule.as_ref().unwrap_or(rule);
        let mut children = if rule.settings.format_children {
            children
        } else {
            Vec::new()
        };
        let content_start = self.content_start(block);
        if packages::equation_floats::ieee_box(&block.name)
            && (source.contains(r"\IEEEeqnarraydefcol")
                || !column_spec::equation_header_argument(&source[block.body.start..content_start])
                    .is_some_and(|cols| {
                        !cols.is_empty() && cols.bytes().all(|byte| b"lcrLCR".contains(&byte))
                    }))
        {
            return Ok(children);
        }
        let opaque = alignment_opaque_ranges(
            content_start..block.body.end,
            tree.ranges,
            tree.uncovered,
            protected,
        );
        let diagram_rule = self.diagram_rule(block, rule, content_start)?;
        let rule = diagram_rule.as_ref().unwrap_or(rule);
        let math_cells = self.math_cells(block, blocks, rule, &opaque);
        let label_layout =
            self.label_layout(block, rule, content_start, &opaque, math_cells.as_ref());
        let labels_only = (equation_labels::ADDITIONAL_ENVIRONMENTS.contains(&block.name.as_str())
            || matches!(block.name.as_str(), "multline" | "multline*"))
            && !config.config.alignment.environments.contains(&block.name)
            && !config.config.alignment.rules.contains_key(&block.name);
        if labels_only && label_layout.is_none() {
            return self.join_label_rows(
                block,
                content_start,
                &opaque,
                math_cells.as_ref(),
                children,
                joined_cells,
            );
        }
        let columns = self.columns(block, rule, content_start, declared_column_types);
        let fold = self.row_fold(
            block,
            rule,
            blocks,
            math_cells
                .as_ref()
                .filter(|_| config.config.math.wrap == MathWrap::Break),
        );
        let data_end = data_ends
            .get(&block.begin)
            .copied()
            .unwrap_or(block.body.end)
            .clamp(content_start, block.body.end);
        let data_start = data_starts
            .get(&block.begin)
            .copied()
            .unwrap_or(content_start)
            .clamp(content_start, data_end);
        let intertext = label_layout.is_some() || self.supports_intertext(block);
        let builtin = block.environment
            && !self.declared_default(&block.name)
            && !config
                .config
                .syntax
                .environment_arguments
                .contains_key(&block.name);
        let available = |name: &str| {
            !self.analysis.declared_commands().contains(name)
                && !config.config.syntax.commands.contains_key(name)
        };
        let mathtools = builtin && mathtools_display(&block.name);
        let rows = row_scanner::split_with_commands(
            source,
            data_start..data_end,
            rule,
            &opaque,
            if ctable { "ctable" } else { &block.name },
            fold.is_some(),
            |name| match name {
                "intertext" | "shortintertext" => intertext,
                "kill" => {
                    builtin
                        && block.name == "longtable"
                        && rule.settings.row_break == DEFAULT_ROW_BREAK
                        && available(name)
                }
                "shortvdotswithin" | "ArrowBetweenLines" => mathtools && available(name),
                "Aboxed" => {
                    builtin
                        && matches!(block.name.as_str(), "align" | "align*")
                        && available(name)
                        && !self.analysis.has_translation_risk()
                        && self
                            .analysis
                            .model()
                            .invocation_context_at(block.begin)
                            .has_package("mathtools")
                        && !config
                            .config
                            .syntax
                            .command_import_events
                            .iter()
                            .any(|event| event.commands.contains_key(name))
                        && !config.config.protect.commands.iter().any(|cmd| cmd == name)
                }
                "MTFlushSpaceAbove" | "MTFlushSpaceBelow" => {
                    mathtools && flush_markers_enabled(&self.analysis, config, block.begin)
                }
                _ => false,
            },
        )?;
        let columns = columns.filter(|_| {
            block.name != "split"
                || rule.settings.delimiter != "&"
                || rule.settings.row_break != DEFAULT_ROW_BREAK
                || !bracketed_sum(source, &rows)
        });
        children.retain(|(range, _)| range.start >= data_start);
        let formatted = format_rows(
            source,
            rows,
            rule,
            &children,
            &opaque,
            &mut RowLayoutContext {
                layout_columns: config.config.layout.columns,
                bracket_columns: (builtin
                    && matches!(block.name.as_str(), "aligned" | "align" | "align*")
                    && rule.settings.justification == Justification::Columns
                    && rule.settings.delimiter == "&"
                    && rule.settings.row_break == DEFAULT_ROW_BREAK
                    && config.config.math.enabled
                    && config.config.math.wrap == MathWrap::Break
                    && !config.config.alignment.rules.contains_key(&block.name))
                .then(|| (config.config.math_columns(), self.newline())),
                characters: self
                    .analysis
                    .has_translation_risk()
                    .then(|| self.analysis.model().document()),
                numeric_matrix: builtin
                    && matches!(rule.settings.numbers, Numbers::All | Numbers::Matrices)
                    && rule.settings.justification == Justification::Columns
                    && rule.settings.delimiter == "&"
                    && rule.settings.row_break == DEFAULT_ROW_BREAK
                    && crate::config::matrix_environment(&block.name)
                    && source[block.body.start..content_start].trim().is_empty(),
                condition_limit: (builtin
                    && rule.features.conditions
                    && rule.settings.delimiter == "&"
                    && rule.settings.row_break == DEFAULT_ROW_BREAK
                    && math_conditions::supports(&block.name)
                    && config
                        .config
                        .math
                        .alignment
                        .condition_separators
                        .iter()
                        .all(|name| available(name))
                    && math_conditions::has_separator(
                        &source[content_start..block.body.end],
                        &config.config.math.alignment.condition_separators,
                    ))
                .then_some((
                    config.config.math_columns(),
                    &config.config.math.alignment.condition_separators,
                )),
                multirow: (builtin
                    && is_tabular_environment(&block.name)
                    && available("multirow")
                    && self
                        .analysis
                        .model()
                        .invocation_context_at(block.begin)
                        .has_package("multirow"))
                .then_some(config),
                selected: tree.selected,
                nested_alignment: tree.roots.binary_search(&index).is_err(),
                math_cells: math_cells.as_ref(),
                joined_cells,
                input: tree.input,
                tab_width: config.config.indent.width,
                column_spec: columns.as_ref(),
                wrap_columns: (columns.is_some()
                    && is_tabular_environment(&block.name)
                    && rule.settings.allows_table_overflow(&block.name)
                    && rule.settings.delimiter == "&"
                    && rule.settings.row_break == DEFAULT_ROW_BREAK
                    && (matches!(
                        config.config.wrap.mode,
                        crate::wrap::WrapMode::Wrap
                            | crate::wrap::WrapMode::Stable
                            | crate::wrap::WrapMode::Rewrap
                    ) || rule.settings.wrap_rows != WrapRows::Off)
                    && !self.analysis.declared_commands().contains("multicolumn")
                    && !config.config.syntax.commands.contains_key("multicolumn")
                    && !config.config.arguments.rules.contains_key("multicolumn")
                    && !config
                        .config
                        .protect
                        .commands
                        .iter()
                        .any(|n| n == "multicolumn"))
                .then(|| full_span::Layout {
                    limit: config.config.layout.columns,
                    newline: self.newline(),
                    unit: config
                        .config
                        .indent
                        .unit("mandatory-argument", "multicolumn"),
                }),
                column_environment: block.environment.then_some(block.name.as_str()),
                label_layout,
                declared_column_types,
                fold: fold.as_ref(),
                protected,
            },
        )?;
        self.finish_block(
            block,
            content_start,
            overlay_rows(source, children, formatted),
        )
    }

    fn finish_block(
        &self,
        block: &Block,
        content_start: usize,
        mut edits: BodyEdits,
    ) -> Result<BodyEdits, FormatError> {
        let source = self.source;
        let config = self.config;
        if let Some(indent) = &block.markup_indent {
            let range = content_start..block.body.end;
            let text = edited_source(source, range.clone(), &edits);
            let indented = indent_markup_body(&text, indent, config)?;
            edits.clear();
            if indented != source[range.clone()] {
                edits.push((range, indented));
            }
        }
        Ok(edits)
    }
}

// Ranges are ordered by start, with the longest first for equal starts. The
// first later range with a larger end is the next one not contained by this
// range. Build these jumps once so parent blocks can skip covered descendants.
fn next_uncovered_ranges(ranges: &[Range<usize>]) -> Vec<usize> {
    let mut next = vec![ranges.len(); ranges.len()];
    let mut stack: Vec<usize> = Vec::new();
    for index in (0..ranges.len()).rev() {
        while stack
            .last()
            .is_some_and(|&later| ranges[later].end <= ranges[index].end)
        {
            stack.pop();
        }
        if let Some(&later) = stack.last() {
            next[index] = later;
        }
        stack.push(index);
    }
    next
}

fn bracketed_sum(source: &str, rows: &AlignmentRows) -> bool {
    let mut crosses_bracket = false;
    for row in rows.iter() {
        let [left, right] = row.cells else {
            return false;
        };
        let left = source[left.clone()].trim();
        let right = source[right.clone()].trim_start();
        if left.is_empty() || !right.starts_with(['+', '-']) {
            return false;
        }
        crosses_bracket |= left.rfind('[') > left.rfind(']') && right.contains(']');
    }
    crosses_bracket
}

fn align_bracketed_formulas(
    rows: &mut [MeasuredRow],
    settings: &AlignmentConfig,
    limit: usize,
    newline: &str,
    tab_width: usize,
    protected: &[Range<usize>],
) {
    if rows.len() < 2
        || !rows.iter().all(|row| {
            row.eligible()
                && row.starts_physical_line
                && row.columns == 2
                && matches!(&*row.cells, [left, right] if left.text.starts_with('[')
                    && left.text.contains(',') && right.text.starts_with('=')
                    && !left.text.contains(['%', '#', '$', '\\'])
                    && !syntax::overlaps(&left.source, protected))
        })
    {
        return;
    }
    let gap = settings.spaces_before + 1 + settings.spaces_after;
    let tail = rows
        .iter()
        .map(|row| row.cells[1].width + row.tail_width(settings))
        .max()
        .unwrap_or(0);
    for row in rows {
        let indent = trailing_indent_width(&row.prefix, tab_width);
        let available = limit.saturating_sub(indent + gap);
        let budget = (available / 2).min(available.saturating_sub(tail));
        let left = &mut row.cells[0];
        left.justification = Some(Justification::Left);
        if left.width <= budget && !left.text.contains('\n') {
            continue;
        }
        let text = crate::math_join::flatten_cell(&left.text, false, false)
            .map_or_else(|| Cow::Borrowed(left.text.as_ref()), Cow::Owned);
        let mut start = 0;
        while let Some(end) = syntax::balanced_end(&text, start, b'[', b']') {
            let rest = text[end..].trim_start();
            let Some(term) = rest.strip_prefix(['+', '-']).map(str::trim_start) else {
                break;
            };
            if !term.starts_with('[')
                || measure_width(&text[..end], settings.width) + indent > limit
            {
                break;
            }
            let width = 1 + measure_width(term, settings.width);
            if width <= budget {
                left.text = format!("{}{newline}{}{term}", &text[..end], &rest[..1]).into();
                left.width = width;
                left.relative_lines = true;
                break;
            }
            start = text.len() - term.len();
        }
    }
}

fn alignment_opaque_ranges(
    body: Range<usize>,
    environments: &[Range<usize>],
    uncovered: &[usize],
    protected: &[Range<usize>],
) -> Vec<Range<usize>> {
    let mut environment_index = environments.partition_point(|range| range.start < body.start);
    let mut environment_ranges = std::iter::from_fn(|| {
        while let Some(range) = environments.get(environment_index) {
            if range.start >= body.end {
                return None;
            }
            if range.end <= body.end {
                let selected = range.clone();
                environment_index = uncovered[environment_index];
                return Some(selected);
            }
            // A crossing range cannot hide a contained child of the current
            // body. Examine its following ranges until one is eligible.
            environment_index += 1;
        }
        None
    })
    .peekable();
    let protected_start = protected.partition_point(|range| range.end <= body.start);
    let mut protected_ranges = protected[protected_start..]
        .iter()
        .take_while(|range| range.start < body.end)
        .map(|range| range.start.max(body.start)..range.end.min(body.end))
        .peekable();
    let mut merged: Vec<Range<usize>> = Vec::new();
    loop {
        let next = match (environment_ranges.peek(), protected_ranges.peek()) {
            (Some(environment), Some(protected)) if environment.start <= protected.start => {
                environment_ranges.next()
            }
            (_, Some(_)) => protected_ranges.next(),
            (Some(_), None) => environment_ranges.next(),
            (None, None) => break,
        }
        .expect("available opaque range");
        if let Some(previous) = merged.last_mut().filter(|range| range.end >= next.start) {
            previous.end = previous.end.max(next.end);
        } else {
            merged.push(next);
        }
    }
    merged
}

// TikZ matrix headers may contain options, a node name, and a position.
// Only the final brace body is aligned; option values remain opaque.
fn matrix_command_body(source: &str, mut cursor: usize) -> Option<(Range<usize>, usize)> {
    loop {
        cursor = trivia::skip(source, cursor);
        match source.as_bytes().get(cursor)? {
            b'[' => cursor = syntax::balanced_end(source, cursor, b'[', b']')?,
            b'(' => cursor = syntax::balanced_end(source, cursor, b'(', b')')?,
            b'{' => {
                let end = syntax::balanced_end(source, cursor, b'{', b'}')?;
                return Some((cursor + 1..end - 1, end));
            }
            b'a' if source[cursor..].starts_with("at")
                && source
                    .as_bytes()
                    .get(cursor + 2)
                    .is_some_and(|c| c.is_ascii_whitespace() || *c == b'(') =>
            {
                cursor += 2;
                while source
                    .as_bytes()
                    .get(cursor)
                    .is_some_and(u8::is_ascii_whitespace)
                {
                    cursor += 1;
                }
                if source.as_bytes().get(cursor) != Some(&b'(') {
                    return None;
                }
            }
            _ => return None,
        }
    }
}

static MARKUP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^[ \t]*%\*[ \t]*\\(begin|end)\{([^{}\r\n]+)\}[^\r\n]*(?:\r?\n|$)")
        .expect("static markup pattern")
});

struct MarkupOpening<'source> {
    name: &'source str,
    marker: Range<usize>,
    indent: String,
}

fn markup_blocks(
    source: &str,
    config: &CompiledConfig,
    protected: &[Range<usize>],
) -> Result<Vec<Block>, FormatError> {
    let mut stack: Vec<MarkupOpening<'_>> = Vec::new();
    let mut blocks = Vec::new();
    for captures in MARKUP.captures_iter(source) {
        let marker = captures
            .get(0)
            .expect("a markup match has a whole-match span");
        if syntax::is_protected(marker.start(), protected) {
            continue;
        }
        let (line, [boundary, name]) = captures.extract();
        if boundary == "begin" {
            let leading = &line[..line.len() - line.trim_start_matches([' ', '\t']).len()];
            let base = stack
                .last()
                .map_or(leading, |parent| parent.indent.as_str());
            let indent = format!("{base}{}", config.config.indent.unit("environment", name));
            stack.push(MarkupOpening {
                name,
                marker: marker.range(),
                indent,
            });
        } else if let Some(opening) = stack.pop() {
            if opening.name != name {
                return Err(FormatError::Syntax(format!(
                    "mismatched alignment markup {:?} and {name:?}",
                    opening.name
                )));
            }
            if config
                .alignment
                .rules
                .get(name)
                .is_some_and(|r| r.settings.enabled)
            {
                blocks.push(Block {
                    begin: opening.marker.start,
                    body: opening.marker.end..marker.start(),
                    end: marker.end(),
                    name: name.into(),
                    children: Vec::new(),
                    environment: false,
                    markup_indent: Some(opening.indent),
                });
            }
        } else if config
            .alignment
            .rules
            .get(name)
            .is_some_and(|r| r.settings.enabled)
        {
            return Err(FormatError::Syntax(format!(
                "unexpected alignment markup end {name:?}"
            )));
        }
    }
    if let Some(opening) = stack.iter().find(|opening| {
        config
            .alignment
            .rules
            .get(opening.name)
            .is_some_and(|r| r.settings.enabled)
    }) {
        return Err(FormatError::Syntax(format!(
            "unclosed alignment markup {:?}",
            opening.name
        )));
    }
    Ok(blocks)
}

fn indent_markup_body(
    source: &str,
    indent: &str,
    config: &CompiledConfig,
) -> Result<String, FormatError> {
    let protected = syntax::protected_ranges(source, &config.config)?;
    // Child markup bodies already received their absolute indentation in the
    // bottom-up alignment pass. Parent passes adjust the marker lines only.
    let mut children = Vec::new();
    let mut stack: Vec<(&str, usize)> = Vec::new();
    for captures in MARKUP.captures_iter(source) {
        let marker = captures
            .get(0)
            .expect("a markup match has a whole-match span");
        if syntax::is_protected(marker.start(), &protected) {
            continue;
        }
        let (_, [boundary, name]) = captures.extract();
        if boundary == "begin" {
            stack.push((name, marker.end()));
        } else if let Some((opening, start)) = stack.pop()
            && opening == name
            && config
                .alignment
                .rules
                .get(name)
                .is_some_and(|r| r.settings.enabled)
        {
            children.push(start..marker.start());
        }
    }
    children.sort_by_key(|r| (r.start, Reverse(r.end)));
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(children.len());
    for range in children {
        if let Some(previous) = merged.last_mut().filter(|r| r.end >= range.start) {
            previous.end = previous.end.max(range.end);
        } else {
            merged.push(range);
        }
    }
    let children = merged;
    let mut offset = 0;
    let mut base = usize::MAX;
    for line in source.split_inclusive('\n') {
        if !line.trim().is_empty()
            && !syntax::is_protected(offset, &protected)
            && !syntax::is_protected(offset, &children)
        {
            base = base.min(line.len() - line.trim_start_matches([' ', '\t']).len());
        }
        offset += line.len();
    }
    let base = if base == usize::MAX { 0 } else { base };
    let mut edits = EditPlan::new();
    offset = 0;
    for line in source.split_inclusive('\n') {
        if !line.trim().is_empty()
            && !syntax::is_protected(offset, &protected)
            && !syntax::is_protected(offset, &children)
        {
            let leading = line.len() - line.trim_start_matches([' ', '\t']).len();
            let mut replacement = indent.to_owned();
            if !line[leading..].starts_with("%*") {
                replacement.push_str(&line[base.min(leading)..leading]);
            }
            if replacement != line[..leading] {
                edits.replace(offset..offset + leading, replacement);
            }
        }
        offset += line.len();
    }
    edits.apply_ordered(source)
}

type BodyEdits = Vec<(Range<usize>, String)>;

fn overlay_rows(source: &str, children: BodyEdits, rows: BodyEdits) -> BodyEdits {
    if rows.is_empty() {
        return children;
    }
    let mut children = children.into_iter().peekable();
    let mut result = Vec::new();
    for (range, text) in rows {
        while children
            .peek()
            .is_some_and(|(child, _)| child.end <= range.start)
        {
            result.push(children.next().unwrap());
        }
        while children
            .next_if(|(child, _)| child.start < range.end)
            .is_some()
        {}
        push_row_edits(source, range, text, &mut result);
    }
    result.extend(children);
    result
}

fn push_row_edits(source: &str, range: Range<usize>, text: String, edits: &mut BodyEdits) {
    let original = &source[range.clone()];
    if original == text {
        return;
    }
    let checkpoint = edits.len();
    let mut retained = 0usize;
    let (mut before, mut after) = (0, 0);
    while before < original.len() || after < text.len() {
        let common = original.as_bytes()[before..]
            .iter()
            .zip(&text.as_bytes()[after..])
            .take_while(|(left, right)| left == right)
            .count();
        before += common;
        after += common;
        let old_spaces = original.as_bytes()[before..]
            .iter()
            .take_while(|byte| matches!(byte, b' ' | b'\t'))
            .count();
        let new_spaces = text.as_bytes()[after..]
            .iter()
            .take_while(|byte| matches!(byte, b' ' | b'\t'))
            .count();
        if before == original.len() && after == text.len() {
            return;
        }
        let anchor = if old_spaces == 0 {
            original[..original.floor_char_boundary(before)]
                .chars()
                .next_back()
                .map_or(0, char::len_utf8)
        } else {
            0
        };
        retained += size_of::<(Range<usize>, String)>() + anchor + new_spaces;
        if old_spaces == 0 && (new_spaces == 0 || anchor == 0 || common < anchor)
            || retained >= text.len()
        {
            edits.truncate(checkpoint);
            edits.push((range, text));
            return;
        }
        edits.push((
            range.start + before - anchor..range.start + before + old_spaces,
            text[after - anchor..after + new_spaces].to_owned(),
        ));
        before += old_spaces;
        after += new_spaces;
    }
}

fn edited_source<'a>(
    source: &'a str,
    range: Range<usize>,
    edits: &[(Range<usize>, String)],
) -> Cow<'a, str> {
    let first = edits.partition_point(|(edit, _)| edit.end <= range.start);
    let relevant = edits[first..]
        .iter()
        .take_while(|(edit, _)| edit.start < range.end);
    if !relevant
        .clone()
        .any(|(edit, _)| edit.start >= range.start && edit.end <= range.end)
    {
        return Cow::Borrowed(&source[range]);
    }
    let mut output = String::with_capacity(range.len());
    let mut cursor = range.start;
    for (edit, text) in relevant {
        if edit.start >= cursor && edit.end <= range.end {
            output.push_str(&source[cursor..edit.start]);
            output.push_str(text);
            cursor = edit.end;
        }
    }
    output.push_str(&source[cursor..range.end]);
    Cow::Owned(output)
}

fn line_end(source: &str, cursor: usize, end: usize) -> usize {
    source[cursor..end]
        .find('\n')
        .map_or(end, |n| cursor + n + 1)
}

/// A run of arrows belongs to a node when every remaining outer token is
/// part of an arrow invocation. Braced labels can themselves contain commands.
fn diagram_arrows(cell: &str, base: &str, index: usize, layout: &RowFold) -> Option<String> {
    if !cell.contains(r"\ar") || cell.contains('%') {
        return None;
    }
    let mut cursor = 0;
    let mut arrows = Vec::new();
    while cursor < cell.len() {
        match cell.as_bytes()[cursor] {
            b'{' if arrows.is_empty() => {
                cursor = syntax::balanced_end(cell, cursor, b'{', b'}')?;
            }
            b'\\' => {
                let (name, end) = syntax::command_at(cell, cursor)?;
                if !matches!(name, "ar" | "arrow") {
                    if !arrows.is_empty() || matches!(name, "verb" | "verb*" | "begin") {
                        return None;
                    }
                    cursor = end;
                    continue;
                }
                let start = cursor;
                cursor = trivia::skip(cell, end);
                let args = cursor;
                // New brackets and legacy [options]{direction}[options]{label}.
                while let Some(open @ (b'[' | b'{')) = cell.as_bytes().get(cursor).copied() {
                    let open_at = cursor;
                    cursor = syntax::balanced_end(
                        cell,
                        cursor,
                        open,
                        if open == b'[' { b']' } else { b'}' },
                    )?;
                    if open == b'[' && explicit_arrow_source(&cell[open_at + 1..cursor - 1]) {
                        return None;
                    }
                    let next = trivia::skip(cell, cursor);
                    if !matches!(cell.as_bytes().get(next), Some(b'[' | b'{')) {
                        break;
                    }
                    cursor = next;
                }
                if args == cursor {
                    return None;
                }
                arrows.push(start..cursor);
            }
            byte if arrows.is_empty() || byte.is_ascii_whitespace() => cursor += 1,
            _ => return None,
        }
    }
    if arrows.len() < 2 {
        return None;
    }
    let first = arrows[0].start;
    let node = cell[..first].trim_end_matches([' ', '\t', '\r', '\n']);
    let mut out = node.to_owned();
    for (i, arrow) in arrows.into_iter().enumerate() {
        // A tight first arrow in a text-mode node must not acquire a space.
        if i > 0 || first > node.len() {
            out.push_str(layout.newline);
            out.push_str(base);
            if index > 0 {
                out.push_str(&layout.unit);
            }
            out.push_str(&layout.unit);
        }
        out.push_str(&cell[arrow]);
    }
    Some(out)
}

fn explicit_arrow_source(options: &str) -> bool {
    packages::keys::definition_entries(options)
        .iter()
        .any(|range| {
            options[range.clone()]
                .split_once('=')
                .is_some_and(|(key, _)| key.trim() == "from")
        })
}

struct MeasuredCell<'source> {
    relative_lines: bool,
    table_math: bool,
    source: Range<usize>,
    text: Cow<'source, str>,
    span: usize,
    width: usize,
    measure: bool,
    decimal_at: Option<usize>,
    justification: Option<Justification>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RowRole {
    Structural,
    PreservedData,
    AlignedData,
}

struct MeasuredRow<'source, 'arena> {
    equation_label: Option<equation_labels::Annotation<'source>>,
    folded: bool,
    ends_section: bool,
    original: Range<usize>,
    prefix: Cow<'source, str>,
    starts_physical_line: bool,
    suffix: &'source str,
    terminator_length: usize,
    cells: &'arena mut [MeasuredCell<'source>],
    delimiters: &'arena mut [&'source str],
    columns: usize,
    role: RowRole,
}

struct RowLayoutContext<'layout> {
    layout_columns: usize,
    bracket_columns: Option<(usize, &'layout str)>,
    characters: Option<&'layout crate::source_document::SourceDocument>,
    numeric_matrix: bool,
    condition_limit: Option<(usize, &'layout [String])>,
    multirow: Option<&'layout CompiledConfig>,
    selected: Option<&'layout dyn Fn(Range<usize>) -> bool>,
    nested_alignment: bool,
    math_cells: Option<&'layout MathCells<'layout>>,
    joined_cells: &'layout mut bool,
    label_layout: Option<equation_labels::Layout<'layout>>,
    protected: &'layout [Range<usize>],
    fold: Option<&'layout RowFold>,
    input: AlignmentInput,
    tab_width: usize,
    column_spec: Option<&'layout column_spec::TableSpec>,
    column_environment: Option<&'layout str>,
    wrap_columns: Option<full_span::Layout>,
    declared_column_types: &'layout column_spec::DeclaredTypes,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TableMath {
    Disabled,
    Ordinary,
    CompactMatrices,
}

struct RowFold {
    natural_terminator: bool,
    adaptive: bool,
    table_math: TableMath,
    fold_at_width: bool,
    diagram_limit: Option<usize>,
    limit: usize,
    environment_indent: String,
    unit: String,
    newline: &'static str,
}

struct MathCells<'layout> {
    align_pairs: bool,
    first_column_only: bool,
    config: &'layout CompiledConfig,
    opaque: &'layout [Range<usize>],
    analysis: &'layout SourceAnalysis<'layout>,
    columns: usize,
    newline: &'layout str,
}

impl MathCells<'_> {
    fn literal_math_atom(&self, body: &str) -> bool {
        let mut atom = body.trim();
        while let Some(inner) = atom
            .strip_prefix('{')
            .and_then(|inner| inner.strip_suffix('}'))
        {
            atom = inner.trim();
        }
        if let Some((name, end)) = syntax::command_at(atom, 0) {
            if self.analysis.declared_commands().contains(name)
                || self.config.config.syntax.commands.contains_key(name)
            {
                return false;
            }
            atom = atom[end..].trim();
            if atom.is_empty() {
                return crate::math_layout::greek_letter(name);
            }
            if !matches!(
                name,
                "rm" | "mathrm"
                    | "mathbf"
                    | "mathit"
                    | "mathsf"
                    | "mathtt"
                    | "mathcal"
                    | "mathbb"
                    | "mathfrak"
            ) {
                return false;
            }
            if let Some(inner) = atom
                .strip_prefix('{')
                .and_then(|inner| inner.strip_suffix('}'))
            {
                atom = inner.trim();
            }
        }
        atom.len() == 1 && atom.as_bytes()[0].is_ascii_alphanumeric()
    }

    fn can_wrap(&self, cell: &MeasuredCell<'_>) -> bool {
        if cell.text.is_empty()
            || cell.text.contains(['%', '#', '$'])
            || cell.text.contains(r"\\")
            || syntax::overlaps(&cell.source, self.opaque)
        {
            return false;
        }
        let declared = self.analysis.declared_commands();
        if declared.is_empty() && self.config.config.syntax.commands.is_empty() {
            return true;
        }
        let model = self.analysis.model();
        let source = model.source();
        let commands = source[cell.source.clone()].match_indices('\\');
        for (offset, _) in commands {
            let at = cell.source.start + offset;
            let Some((name, end)) = syntax::command_at(source, at) else {
                return false;
            };
            if self.config.config.syntax.commands.contains_key(name) {
                return false;
            }
            if declared.contains(name) {
                let rule = model.invocation_rule(at);
                if let Some(rule) = rule
                    && matches!(&rule.meaning, crate::source_model::RuleMeaning::Arguments(args) if args.slots().next().is_none())
                    && let Some(crate::source_model::BindingSite::Declaration(index)) =
                        rule.expansion.as_deref().map(|expansion| &expansion.site)
                    && let Some(definition) = model.declarations().get(*index)
                    && self.literal_math_atom(&source[definition.body.clone()])
                {
                    continue;
                }
                if crate::math_layout::command_signature(name).is_none()
                    && !crate::math_layout::known_math_command(name)
                    && let Some(crate::source_model::RuleMeaning::Arguments(args)) =
                        rule.map(|rule| &rule.meaning)
                    && args.slots().next().is_some()
                    && args
                        .slots()
                        .try_fold(end, |pos, slot| {
                            let input = &source[..cell.source.end];
                            let start = input.len() - input[pos..].trim_start().len();
                            (slot == b'm').then(|| syntax::literal_group_end(input, start))?
                        })
                        .is_some()
                {
                    continue;
                }
                let braced = crate::math_layout::command_signature(name)
                    .is_some_and(|sig| sig.shape == "m")
                    && source[end..].trim_start().starts_with('{');
                if !braced
                    || !rule.is_some_and(|rule| {
                        matches!(&rule.meaning, crate::source_model::RuleMeaning::Arguments(args)
                        if args.slots().eq(*b"m"))
                    })
                {
                    return false;
                }
            }
        }
        true
    }

    fn reflow_pairs(&self, rows: &mut [MeasuredRow], settings: &AlignmentConfig, tab_width: usize) {
        let gap = settings.spaces_before + 1 + settings.spaces_after;
        let paired = |row: &MeasuredRow| {
            row.eligible() && row.starts_physical_line && !row.folded && row.cells.len() == 2
        };
        if !rows.iter().any(|row| {
            paired(row)
                && trailing_indent_width(&row.prefix, tab_width) + row.cells[0].width + gap
                    > self.columns
        }) {
            return;
        }
        for row in rows.iter_mut().filter(|row| paired(row)) {
            let indent = trailing_indent_width(&row.prefix, tab_width);
            let tail = gap
                + row.cells[1].width
                + row.tail_width(settings)
                + row
                    .equation_label
                    .map_or(0, |label| 1 + measure_width(label.text, settings.width));
            let left = &mut row.cells[0];
            if left.relative_lines
                || !left.measure
                || left.text.contains('\n')
                || indent + left.width + tail <= self.columns
                || !self.can_wrap(left)
            {
                continue;
            }
            if let Some(wrapped) = crate::math_layout::break_alignment_cell(
                &left.text,
                self.config,
                self.analysis.declared_commands(),
                indent,
                self.columns,
                if indent + tail < self.columns {
                    tail
                } else {
                    gap
                },
                self.newline,
            )
            .filter(|text| text.contains('\n'))
            {
                left.width = measure_width(&wrapped, settings.width).saturating_sub(indent);
                left.text = wrapped.into();
                left.justification = Some(Justification::Left);
            }
        }
    }

    fn reflow_short_row(
        &self,
        row: &mut MeasuredRow,
        grid: &SectionGrid,
        settings: &AlignmentConfig,
        tab_width: usize,
    ) -> bool {
        if row.columns != 1 || !row.starts_physical_line || !grid.aligns_break(row, settings) {
            return false;
        }
        let indent = trailing_indent_width(&row.prefix, tab_width);
        let tail = row.tail_width(settings);
        let reserve = grid.missing_width(1);
        let [cell] = &mut *row.cells else {
            return false;
        };
        if cell.relative_lines
            || cell.text.contains('\n')
            || indent + cell.width + reserve + tail <= self.columns
            || !self.can_wrap(cell)
        {
            return false;
        }
        let declared = self.analysis.declared_commands();
        let text = cell.text.as_ref();
        let opener = r"\lefteqn{";
        let wrapped = if text.starts_with(opener)
            && syntax::literal_group_end(text, opener.len() - 1) == Some(text.len())
            && !declared.contains("lefteqn")
            && !self.config.config.syntax.commands.contains_key("lefteqn")
        {
            let body = text[opener.len()..text.len() - 1].trim_matches([' ', '\t']);
            let start = indent + tab_width;
            let inner = crate::math_layout::break_alignment_cell(
                body,
                self.config,
                declared,
                start,
                self.columns,
                0,
                self.newline,
            );
            let newline = self.newline;
            format!(
                "\\lefteqn{{{newline}{}{}{newline}{}}}",
                " ".repeat(start),
                inner.as_deref().unwrap_or(body),
                " ".repeat(indent)
            )
        } else {
            let reserved = if indent + reserve + tail < self.columns {
                reserve + tail
            } else {
                tail
            };
            let Some(wrapped) = crate::math_layout::break_alignment_cell(
                text,
                self.config,
                declared,
                indent,
                self.columns,
                reserved,
                self.newline,
            )
            .filter(|wrapped| wrapped.contains('\n')) else {
                return false;
            };
            wrapped
        };
        cell.width = measure_width(&wrapped, settings.width).saturating_sub(indent);
        cell.text = wrapped.into();
        cell.justification = Some(Justification::Left);
        true
    }

    fn reflow_formula(&self, row: &mut MeasuredRow, settings: &AlignmentConfig, tab_width: usize) {
        let tail = row.tail_width(settings);
        let indent = trailing_indent_width(&row.prefix, tab_width);
        let [cell] = &mut *row.cells else { return };
        if !row.starts_physical_line || cell.relative_lines {
            return;
        }
        let annotation_start = if self.align_pairs {
            None
        } else {
            cell.text
                .match_indices(self.newline)
                .find_map(|(index, ending)| {
                    let line = cell.text[index + ending.len()..].trim_start_matches([' ', '\t']);
                    annotation_name(line).map(|_| index)
                })
        };
        let (formula, annotations) = cell
            .text
            .split_at(annotation_start.unwrap_or(cell.text.len()));
        let text = crate::math_join::flatten_cell(formula, !self.config.config.math.spacing, false)
            .map_or(Cow::Borrowed(formula), Cow::Owned);
        let tail = if annotations.is_empty() { tail } else { 0 };
        let width = measure_width(&text, settings.width);
        if text.contains('\n') {
            return;
        }
        if indent + width + tail <= self.columns {
            if annotation_start.is_some()
                && let Cow::Owned(mut joined) = text
                && self.can_wrap(cell)
            {
                cell.width = width;
                joined.push_str(annotations);
                cell.text = joined.into();
            }
            return;
        }
        if !self.can_wrap(cell) {
            return;
        }
        if let Some(mut wrapped) = crate::math_layout::break_alignment_cell(
            &text,
            self.config,
            self.analysis.declared_commands(),
            indent,
            self.columns,
            tail,
            self.newline,
        ) {
            cell.width = measure_width(&wrapped, settings.width);
            wrapped.push_str(annotations);
            cell.text = wrapped.into();
            cell.measure = false;
        }
    }

    fn write(
        &self,
        cell: &MeasuredCell<'_>,
        output: &mut String,
        tail: usize,
        indent: usize,
        limit: usize,
    ) {
        let line = output.rsplit('\n').next().unwrap_or("");
        let column = wrap::display_width(line, 0, self.config.config.indent.width);
        let columns = self.columns.min(limit);
        if column + cell.width + tail <= columns || cell.text.contains('\n') || !self.can_wrap(cell)
        {
            output.push_str(&cell.text);
            return;
        }
        let wrap = |start| {
            crate::math_layout::break_alignment_cell(
                &cell.text,
                self.config,
                self.analysis.declared_commands(),
                start,
                columns,
                tail,
                self.newline,
            )
        };
        let fits = |text: &str, start| {
            let mut lines = text.lines().peekable();
            let mut offset = start;
            while let Some(line) = lines.next() {
                if offset
                    + UnicodeWidthStr::width(line)
                    + usize::from(lines.peek().is_none()) * tail
                    > columns
                {
                    return false;
                }
                offset = 0;
            }
            true
        };
        let wrapped = wrap(column);
        if let Some(text) = wrapped.as_deref().filter(|text| fits(text, column)) {
            output.push_str(text);
        } else if column > indent && !line.trim().is_empty() {
            let end = output.trim_end_matches([' ', '\t']).len();
            output.truncate(end);
            output.push_str(self.newline);
            output.extend(std::iter::repeat_n(' ', indent));
            if indent + cell.width + tail > columns
                && let Some(text) = wrap(indent)
            {
                output.push_str(&text);
            } else {
                output.push_str(&cell.text);
            }
        } else {
            output.push_str(wrapped.as_deref().unwrap_or(&cell.text));
        }
    }
}

fn data_cells<'a>(
    source: &'a str,
    rows: &'a [MeasuredRow<'_, '_>],
) -> impl Iterator<Item = (usize, usize, Range<usize>)> + 'a {
    let mut row_number = 0;
    rows.iter().flat_map(move |row| {
        // Standalone row styles still apply to the next logical data row.
        let start = trivia::skip_until(source, row.original.start, row.original.end);
        let style = !row.data_row()
            && syntax::command_at(source, start)
                .is_some_and(|(name, _)| matches!(name, "SetRow" | "SetRows"));
        let prefix = style.then(|| (row_number + 1, 1, row.original.clone()));
        if row.data_row() {
            row_number += 1;
        }
        let mut column_number = 0;
        prefix
            .into_iter()
            .chain(
                row.cells
                    .iter()
                    .filter(move |_| row.data_row())
                    .map(move |cell| {
                        column_number += cell.span;
                        (row_number, column_number, cell.source.clone())
                    }),
            )
    })
}
fn merge_spanned_cells(
    row: &mut MeasuredRow,
    index: usize,
    span: usize,
    settings: &AlignmentConfig,
) -> bool {
    if span > row.cells.len() - index
        || row.cells[index + 1..index + span]
            .iter()
            .any(|cell| !cell.text.is_empty())
    {
        return false;
    }
    let mut text = row.cells[index].text.to_string();
    for offset in 0..span - 1 {
        text.extend(std::iter::repeat_n(' ', settings.spaces_before));
        text.push_str(row.delimiters[index + offset]);
        text.extend(std::iter::repeat_n(' ', settings.spaces_after));
    }
    row.cells[index].width = measure_width(&text, settings.width);
    row.cells[index].text = Cow::Owned(text);
    row.cells[index].span = span;
    for placeholder in &mut row.cells[index + 1..index + span] {
        placeholder.span = 0;
    }
    true
}

fn compact_spanned_cells(row: &mut MeasuredRow<'_, '_>) {
    // Keep the delimiter following each complete span. Move live
    // cells within this row once, without shifting any other row.
    let mut write = 0;
    for read in 0..row.cells.len() {
        let span = row.cells[read].span;
        if span == 0 {
            continue;
        }
        row.cells.swap(read, write);
        if let Some(&delimiter) = row.delimiters.get(read + span - 1) {
            row.delimiters[write] = delimiter;
        }
        write += 1;
    }
    row.cells = &mut std::mem::take(&mut row.cells)[..write];
    row.delimiters = &mut std::mem::take(&mut row.delimiters)[..write.saturating_sub(1)];
}

fn table_dimensions(rows: &[MeasuredRow<'_, '_>], spec: &column_spec::TableSpec) -> (usize, usize) {
    let row_count = rows.iter().filter(|row| row.data_row()).count();
    let column_count = rows
        .iter()
        .filter(|row| row.data_row())
        .map(|row| row.columns)
        .max()
        .unwrap_or(0)
        .max(spec.column_count());
    (row_count, column_count)
}

fn apply_column_spec(
    source: &str,
    opaque: &[Range<usize>],
    rows: &mut [MeasuredRow<'_, '_>],
    spec: &column_spec::TableSpec,
    settings: &AlignmentConfig,
) {
    let (row_count, column_count) = table_dimensions(rows, spec);
    let mut omitted: Vec<(usize, usize, usize, usize)> = Vec::new();
    let body_styles = if spec.is_tabularray() {
        let cells = data_cells(source, rows);
        let Ok(styles) = column_spec::TableSpec::body_styles(source, opaque, cells) else {
            return;
        };
        Some(styles)
    } else {
        None
    };
    let mut logical_row = 0;
    for row in rows {
        if !row.data_row() {
            continue;
        }
        logical_row += 1;
        if !row.eligible() {
            continue;
        }
        if body_styles
            .as_ref()
            .is_some_and(|styles| !styles.row_supported(logical_row))
        {
            row.preserve();
            continue;
        }
        // Obsolete multicolumn calls in tabularray do not share SetCell's
        // physical-placeholder grammar. Retain the earlier conservative path.
        if spec.is_tabularray() && row.cells.iter().any(|cell| cell.span != 1) {
            continue;
        }
        let mut merged = false;
        let mut index = 0;
        let mut column = 1;
        while index < row.cells.len() {
            let covered =
                omitted
                    .iter()
                    .any(|&(first_row, last_row, first_column, last_column)| {
                        (first_row..=last_row).contains(&logical_row)
                            && (first_column..=last_column).contains(&column)
                            && (logical_row != first_row || column != first_column)
                    });
            if covered {
                row.cells[index].measure = false;
                row.cells[index].justification = Some(Justification::Left);
                column += row.cells[index].span;
                index += 1;
                continue;
            }
            let mut style = spec.style(logical_row, column, row_count, column_count);
            if let Some(styles) = &body_styles {
                let local = styles.style(logical_row, column);
                if local.justification.is_some() {
                    style.decimal = local.decimal;
                }
                style.justification = local.justification.or(style.justification);
                style.colspan = local.colspan.or(style.colspan);
                style.rowspan = local.rowspan.or(style.rowspan);
            }
            let cell = &mut row.cells[index];
            if matches!(settings.numbers, Numbers::All | Numbers::Tables)
                && cell.justification.is_none()
                && cell.span == 1
                && style.colspan.unwrap_or(1) == 1
            {
                cell.decimal_at = style
                    .decimal
                    .and_then(|marker| decimal_anchor(&cell.text, marker));
            }
            cell.justification = cell.justification.or(style.justification);
            let span = if spec.is_tabularray() {
                style.colspan.unwrap_or(1)
            } else {
                row.cells[index].span
            };
            if spec.is_tabularray() && span > 1 && !merge_spanned_cells(row, index, span, settings)
            {
                row.preserve();
                break;
            }
            if spec.is_tabularray() && (span > 1 || style.rowspan.unwrap_or(1) > 1) {
                omitted.push((
                    logical_row,
                    logical_row
                        .saturating_add(style.rowspan.unwrap_or(1) - 1)
                        .min(row_count),
                    column,
                    column + span - 1,
                ));
            }
            column += row.cells[index].span;
            let consumed = if spec.is_tabularray() { span.max(1) } else { 1 };
            merged |= consumed > 1;
            index += consumed;
        }
        if merged {
            compact_spanned_cells(row);
        }
    }
}

fn contains_line_scoped_reader(
    source: &str,
    content_range: Range<usize>,
    protected: &[Range<usize>],
) -> bool {
    let first_reader = protected.partition_point(|r| r.end <= content_range.start);
    protected[first_reader..]
        .iter()
        .take_while(|r| r.start < content_range.end)
        .any(|r| {
            let literal = &source[r.clone()];
            literal.contains("^^")
                || literal.chars().next().is_some_and(|c| {
                    !c.is_alphanumeric()
                        && !c.is_whitespace()
                        && !matches!(c, '\\' | '{' | '[' | '%')
                        && literal.len() > c.len_utf8()
                        && literal.ends_with(c)
                })
        })
        && source[content_range]
            .trim_end_matches(['\r', '\n', ' ', '\t'])
            .contains('\n')
}
fn measure_cell<'a>(
    mut text: Cow<'a, str>,
    body_source: Range<usize>,
    rule: &CompiledRule,
    context: &CellMeasurement<'_>,
    measure_row: bool,
) -> Result<MeasuredCell<'a>, FormatError> {
    let settings = &rule.settings;
    let CellMeasurement {
        characters,
        multirow,
        declared_column_types,
        column_environment,
        fold,
        protected,
    } = *context;
    let translated = characters.is_some_and(|doc| doc.translation_in(body_source.clone()));
    let relative_lines = !translated
        && multirow.is_some_and(|config| {
            crate::argument_layout::continuations::relative_multirow(&mut text, config)
        });
    let override_column = (settings.justification == Justification::Columns)
        .then(|| column_spec::multicolumn(&text, declared_column_types, column_environment))
        .flatten();
    let span = if let Some((span, _)) = override_column {
        span
    } else if settings.multicolumn || settings.justification == Justification::Columns {
        multicolumn_span(&text).unwrap_or(1)
    } else {
        1
    };
    let width = measure_width(&text, settings.width);
    let measure = measure_row
        && !settings
            .dont_measure_literals
            .iter()
            .any(|literal| literal == text.as_ref())
        && !any_match(&rule.dont_measure, &text)?;
    Ok::<_, FormatError>(MeasuredCell {
        relative_lines,
        table_math: !translated
            && fold.is_some_and(|layout| layout.table_math != TableMath::Disabled)
            && !syntax::overlaps(&body_source, protected),
        decimal_at: None,
        source: body_source,
        text,
        span,
        width,
        measure,
        justification: override_column.map(|(_, align)| align),
    })
}
fn trimmed_cell_text<'a>(
    source: &'a str,
    body_source: Range<usize>,
    children: &[(Range<usize>, String)],
) -> Cow<'a, str> {
    let text = edited_source(source, body_source, children);
    let left = text.len() - text.trim_start_matches([' ', '\t', '\r', '\n']).len();
    let end = trim_cell_end(&text).len();
    match text {
        Cow::Borrowed(value) => Cow::Borrowed(&value[left.min(end)..end]),
        Cow::Owned(mut value) => {
            value.truncate(end);
            if left > 0 {
                value.drain(..left.min(end));
            }
            Cow::Owned(value)
        }
    }
}
struct CellMeasurement<'layout> {
    characters: Option<&'layout crate::source_document::SourceDocument>,
    multirow: Option<&'layout CompiledConfig>,
    declared_column_types: &'layout column_spec::DeclaredTypes,
    column_environment: Option<&'layout str>,
    fold: Option<&'layout RowFold>,
    protected: &'layout [Range<usize>],
}
struct RowMeasurement<'source, 'layout> {
    source: &'source str,
    rule: &'layout CompiledRule,
    children: &'layout [(Range<usize>, String)],
    opaque: &'layout [Range<usize>],
    cell: CellMeasurement<'layout>,
    join_continuations: bool,
    math: Option<&'layout MathCells<'layout>>,
    labels: bool,
}
impl<'source> RowMeasurement<'source, '_> {
    fn joinable_math(&self, range: &Range<usize>, text: &str) -> bool {
        if self
            .cell
            .fold
            .is_none_or(|fold| fold.table_math == TableMath::Disabled)
            || text
                .strip_prefix('$')
                .and_then(|body| body.strip_suffix('$'))
                .is_none_or(|body| body.contains(['$', '%', '#']) || body.contains(r"\begin"))
            || syntax::overlaps(range, self.cell.protected)
        {
            return false;
        }
        let first = self.opaque.partition_point(|span| span.end <= range.start);
        self.opaque[first..]
            .iter()
            .take_while(|span| span.start < range.end)
            .all(|span| {
                let part = &self.source[span.clone()];
                part.starts_with('[') && part.ends_with(']')
            })
    }

    fn cell_text(
        &self,
        body_source: &Range<usize>,
        join: bool,
        joined_cells: &mut bool,
    ) -> Cow<'source, str> {
        let text = trimmed_cell_text(self.source, body_source.clone(), self.children);
        if join
            && text.contains('\n')
            && !self
                .cell
                .characters
                .is_some_and(|document| document.translation_in(body_source.clone()))
            && (!syntax::overlaps(body_source, self.opaque)
                || self.joinable_math(body_source, &text))
            && !(self.cell.multirow.is_some() && text.starts_with(r"\multirow"))
        {
            let keep_annotations = self
                .cell
                .column_environment
                .is_some_and(|name| equation_labels::environment(name) || name == "empheq");
            let joined = if let Some(math) = self.math {
                crate::math_join::flatten_cell(
                    &text,
                    !math.config.config.math.spacing,
                    keep_annotations,
                )
                .map_or(text, Cow::Owned)
            } else {
                join_cell_lines(text, keep_annotations)
            };
            *joined_cells |= !joined.contains('\n');
            joined
        } else {
            text
        }
    }
    fn suffix(
        &self,
        row: &Row,
        final_suffix_start: Option<usize>,
        cells: &[MeasuredCell],
    ) -> &'source str {
        let source = self.source;
        if !row.tail.is_empty() {
            return &source[row.tail.clone()];
        }
        let suffix = row.cells.last().map_or("", |range| {
            &source[final_suffix_start.unwrap_or(range.end)..range.end]
        });
        // An empty final cell already receives the configured space
        // after its delimiter. Retain its closing line boundary once.
        if cells.last().is_some_and(|cell| cell.text.is_empty()) {
            suffix.trim_start_matches([' ', '\t'])
        } else {
            suffix
        }
    }
    #[expect(
        clippy::too_many_lines,
        reason = "Recursive measurement shares column state across alignment node kinds."
    )]
    fn measure<'arena>(
        &self,
        row: Row<'_>,
        joined_cells: &mut bool,
        cell_arena: &mut Vec<MeasuredCell<'source>>,
        delimiter_arena: &mut Vec<&'source str>,
    ) -> Result<MeasuredRow<'source, 'arena>, FormatError> {
        let Self {
            source,
            rule,
            children: _,
            opaque,
            cell: ref context,
            join_continuations,
            math,
            labels,
        } = *self;
        let settings = &rule.settings;
        let column_environment = context.column_environment;
        let protected = context.protected;
        let measure_row = !any_match(&rule.dont_measure_rows, &source[row.full.clone()])?;
        let first = row.cells.first().map_or("", |r| &source[r.clone()]);
        let prefix_len = row.cells.first().map_or(0, |range| {
            alignment_trivia_end(source, range.clone(), opaque) - range.start
        });
        let prefix = &first[..prefix_len];
        // A standalone rule or child block may already own the preceding
        // newline, leaving the next physical row with only horizontal indent.
        let starts_physical_line = prefix.contains('\n')
            || row.full.start == 0
            || source.as_bytes().get(row.full.start - 1) == Some(&b'\n');
        let final_suffix_start = row
            .cells
            .last()
            .filter(|_| row.tail.is_empty())
            .map(|range| final_cell_suffix_start(source, range.clone(), opaque));
        let body_range = |index: usize, range: &Range<usize>| {
            let start = range.start + if index == 0 { prefix_len } else { 0 };
            let end = if index + 1 == row.cells.len() {
                final_suffix_start.unwrap_or(range.end)
            } else {
                range.end
            };
            start.min(end)..end
        };
        let unsafe_comment = row
            .cells
            .iter()
            .enumerate()
            .any(|(index, cell)| contains_comment(source, body_range(index, cell), opaque));
        let start = cell_arena.len();
        for (i, range) in row
            .measured_cells(!rule.dont_measure.is_empty())
            .iter()
            .enumerate()
        {
            let body_source = body_range(i, range);
            let text = self.cell_text(
                &body_source,
                join_continuations
                    && !row.standalone
                    && !unsafe_comment
                    && (i == 0 || math.is_none_or(|math| !math.first_column_only)),
                joined_cells,
            );
            cell_arena.push(measure_cell(text, body_source, rule, context, measure_row)?);
        }
        // The implicit break has no visible terminator to align with other rows.
        if row.tail.is_empty()
            && !row.standalone
            && let Some(last) = cell_arena[start..].last_mut()
            && last.text.starts_with(r"\vdotswithin{")
            && source[row.full.end..]
                .trim_start()
                .starts_with(r"\MTFlushSpaceBelow")
        {
            last.measure = false;
        }
        let cells = &cell_arena[start..];
        delimiter_arena.extend(row.delimiters.iter().map(|r| &source[r.clone()]));
        let columns = cells.iter().map(|c| c.span).sum();
        let has_row_break = !row.tail.is_empty();
        let suffix = self.suffix(&row, final_suffix_start, cells);
        let data_row = !row.standalone
            && (has_row_break
                || !row.delimiters.is_empty()
                || cells.iter().any(|cell| !cell.text.is_empty()));
        // Joining physical lines can change line-scoped readers such as
        // ltxdoc short verbatim and TeX character translations. Keep such
        // a row in place when either boundary would move across a line.
        let reader_spans_lines = contains_line_scoped_reader(
            source,
            row.full.start + prefix_len..row.tail.start.min(row.full.end),
            protected,
        ) || context.characters.is_some_and(|document| {
            source[row.full.clone()].trim_end().contains(['\r', '\n'])
                && document.translation_in(row.full.clone())
        });
        // A tabular template ends the cell with \unskip. Inserting a space
        // after explicit glue changes which glue the template removes.
        let explicit_spacing = column_environment.is_some_and(is_tabular_environment)
            && cells.iter().any(|cell| {
                ends_with_hspace(&cell.text)
                    || cell.text.starts_with('\u{3000}')
                    || cell.text.ends_with('\u{3000}')
            });
        let eligible = data_row && !unsafe_comment && !reader_spans_lines && !explicit_spacing;
        Ok::<_, FormatError>(MeasuredRow {
            equation_label: None,
            folded: false,
            ends_section: labels && row.standalone
                || settings.by_section
                    && row.standalone
                    && column_environment
                        .is_some_and(|env| section_boundary(source, row.full.clone(), opaque, env)),
            original: row.full,
            prefix: prefix.into(),
            starts_physical_line,
            suffix,
            terminator_length: row.terminator_length,
            cells: &mut [],
            delimiters: &mut [],
            columns,
            role: if eligible {
                RowRole::AlignedData
            } else if data_row {
                RowRole::PreservedData
            } else {
                RowRole::Structural
            },
        })
    }
}
pub(crate) fn is_tabular_environment(name: &str) -> bool {
    matches!(
        name,
        "tabular" | "tabular*" | "tabularx" | "longtable" | "xltabular" | "tabulary"
    )
}

fn ends_with_hspace(text: &str) -> bool {
    const COMMAND: &str = r"\hspace";
    text.ends_with('}')
        && text.rfind(COMMAND).is_some_and(|at| {
            let start = crate::trivia::skip(text, at + COMMAND.len());
            !syntax::is_escaped(text, at)
                && syntax::balanced_end(text, start, b'{', b'}') == Some(text.len())
        })
}

fn fold_diagram_rows(
    measured: &mut [MeasuredRow],
    protected: &[Range<usize>],
    layout: &RowFold,
    settings: &AlignmentConfig,
    tab_width: usize,
    limit: usize,
) {
    for row in measured
        .iter_mut()
        .filter(|r| r.eligible() && r.starts_physical_line)
    {
        let base = &row.prefix[row.prefix.trim_end_matches([' ', '\t']).len()..];
        // Keep expanded arrow runs stable after the individual lines fit the limit.
        if limit > 0
            && !row.cells.iter().any(|cell| cell.text.contains('\n'))
            && row.natural_width(settings, trailing_indent_width(base, tab_width)) <= limit
        {
            continue;
        }
        for (index, cell) in row.cells.iter_mut().enumerate() {
            if !syntax::overlaps(&cell.source, protected)
                && let Some(text) = diagram_arrows(&cell.text, base, index, layout)
            {
                cell.text = text.into();
                row.folded = true;
            }
        }
    }
}

fn single_empty_gap(settings: &AlignmentConfig, environment: Option<&str>) -> bool {
    settings.delimiter == "&"
        && settings.spaces_before == 1
        && settings.spaces_after == 1
        && environment.is_some_and(|name| {
            name != "tikzcd"
                && (syntax::math_environment(name)
                    || DEFAULT_ENVIRONMENTS.contains(&name) && name.contains("Nice"))
        })
}

fn assign_row_buffers<'source, 'arena>(
    rows: &AlignmentRows,
    measured: &mut [MeasuredRow<'source, 'arena>],
    mut cells: &'arena mut [MeasuredCell<'source>],
    mut delimiters: &'arena mut [&'source str],
    measure_standalone: bool,
) {
    // Split only after both buffers finish growing. Each row then owns a
    // disjoint slice, including during colspan compaction.
    for (raw, row) in rows.iter().zip(measured) {
        let count = raw.measured_cells(measure_standalone).len();
        (row.cells, cells) = cells.split_at_mut(count);
        (row.delimiters, delimiters) = delimiters.split_at_mut(raw.delimiters.len());
    }
}

impl RowLayoutContext<'_> {
    fn preserve_wide_rows(
        &self,
        source: &str,
        measured: &mut [MeasuredRow],
        settings: &AlignmentConfig,
    ) {
        let tabular = self.column_environment.is_some_and(is_tabular_environment);
        let limit = self
            .math_cells
            .map_or(self.layout_columns, |math| math.columns);
        for row in measured.iter_mut().filter(|row| row.eligible()) {
            let multiline_header = tabular
                && row.cells.len() > 1
                && row.cells.iter().any(|cell| cell.span > 1)
                && source[row.original.clone()].trim().contains('\n');
            let scripted_term = self.math_cells.is_some()
                && row.cells.first().is_some_and(|cell| {
                    cell.text.starts_with('[')
                        && syntax::balanced_end(&cell.text, 0, b'[', b']')
                            .is_some_and(|end| layout::follows_with_script(&cell.text[end..]))
                });
            if multiline_header || scripted_term {
                let indent = trailing_indent_width(&row.prefix, self.tab_width);
                if row.natural_width(settings, indent) > limit {
                    row.preserve();
                }
            }
        }
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "Row measurement and rendering share the same source ranges and alignment context."
)]
fn format_rows(
    source: &str,
    rows: AlignmentRows,
    rule: &CompiledRule,
    children: &[(Range<usize>, String)],
    opaque: &[Range<usize>],
    context: &mut RowLayoutContext<'_>,
) -> Result<BodyEdits, FormatError> {
    let RowLayoutContext {
        characters,
        numeric_matrix,
        condition_limit,
        multirow,
        selected,
        nested_alignment,
        math_cells,
        protected,
        fold,
        tab_width,
        column_spec,
        column_environment,
        declared_column_types,
        ..
    } = *context;
    let settings = &rule.settings;
    let join_continuations = math_cells.is_some()
        || column_environment.is_some_and(|name| {
            !packages::math::core_environment(name)
                && !matches!(name.trim_end_matches('*'), "dcases" | "rcases" | "drcases")
                && rows.iter().any(|row| !row.tail.is_empty())
        });
    let cell_layout = math_cells.filter(|_| {
        !(nested_alignment && column_environment.is_some_and(crate::config::matrix_environment))
    });
    let measurement = RowMeasurement {
        source,
        rule,
        children,
        opaque,
        cell: CellMeasurement {
            characters,
            multirow,
            declared_column_types,
            column_environment,
            fold,
            protected,
        },
        labels: context.label_layout.is_some(),
        math: cell_layout,
        join_continuations,
    };
    let mut cell_arena = Vec::new();
    let mut delimiter_arena = Vec::new();
    let mut measured = Vec::with_capacity(rows.iter().len());
    for row in rows.iter() {
        measured.push(measurement.measure(
            row,
            context.joined_cells,
            &mut cell_arena,
            &mut delimiter_arena,
        )?);
    }
    assign_row_buffers(
        &rows,
        &mut measured,
        &mut cell_arena,
        &mut delimiter_arena,
        !rule.dont_measure.is_empty(),
    );
    drop(rows);
    if settings.wrap_rows != WrapRows::Cells && !fold.is_some_and(|layout| layout.adaptive) {
        context.preserve_wide_rows(source, &mut measured, settings);
    }
    if settings.justification == Justification::Columns
        && let Some(spec) = column_spec
    {
        apply_column_spec(source, opaque, &mut measured, spec, settings);
    } else if numeric_matrix {
        align_matrix_numbers(&mut measured);
    }
    if let Some((limit, newline)) = context.bracket_columns {
        align_bracketed_formulas(
            &mut measured,
            settings,
            limit,
            newline,
            tab_width,
            protected,
        );
    }
    if let Some(layout) = fold
        && let Some(limit) = layout.diagram_limit
    {
        fold_diagram_rows(&mut measured, protected, layout, settings, tab_width, limit);
    }
    let writer = SectionWriter {
        condition_limit,
        source,
        settings,
        single_empty_gap: single_empty_gap(settings, column_environment),
        math_grid: column_environment.is_some_and(syntax::math_environment),
        header_wrap: context.wrap_columns.as_ref(),
        opaque,
        declared_column_types,
        overflow_span: column_environment
            .filter(|name| settings.allows_table_overflow(name))
            .and(column_spec)
            .map(column_spec::TableSpec::column_count),
        children,
        input: context.input,
        nested_alignment,
        tab_width,
        fold,
        label_layout: context.label_layout,
        math_cells: cell_layout.filter(|math| math.config.config.math.wrap == MathWrap::Break),
    };
    Ok(writer.write_rows(&mut measured, selected))
}

#[derive(Default)]
struct RowOutput {
    start: usize,
    text: String,
    edits: BodyEdits,
}

impl RowOutput {
    fn finish(&mut self, end: usize) {
        if self.start < end || !self.text.is_empty() {
            self.edits
                .push((self.start..end, std::mem::take(&mut self.text)));
        }
    }

    fn preserve(
        &mut self,
        source: &str,
        range: Range<usize>,
        children: &[(Range<usize>, String)],
        labels: bool,
    ) {
        let boundary = children.partition_point(|(edit, _)| edit.end <= range.end);
        let ends_line = match boundary.checked_sub(1).map(|index| &children[index]) {
            Some((edit, replacement)) if edit.end == range.end && edit.start >= range.start => {
                replacement.ends_with('\n')
            }
            _ => source[range.clone()].ends_with('\n'),
        };
        if ends_line && !labels {
            self.finish(range.start);
            self.start = range.end;
        } else {
            self.text.push_str(&edited_source(source, range, children));
        }
    }
}

fn section_boundary(source: &str, range: Range<usize>, opaque: &[Range<usize>], env: &str) -> bool {
    let mut at = trivia::skip_until(source, range.start, range.end);
    while at < range.end && !syntax::is_protected(at, opaque) {
        let Some(end) = crate::packages::table_rules::rule_end(source, at, range.end, env) else {
            break;
        };
        if syntax::command_at(source, at).is_some_and(|(name, _)| {
            matches!(
                name,
                "midrule" | "endfirsthead" | "endhead" | "endfoot" | "endlastfoot"
            )
        }) {
            return true;
        }
        at = trivia::skip_until(source, end, range.end);
    }
    false
}

fn measure_columns(
    measured: &[MeasuredRow],
    settings: &AlignmentConfig,
    columns: usize,
    overflow_span: Option<usize>,
) -> ColumnWidths {
    let ordinary = |row: &&MeasuredRow<'_, '_>| row.eligible() && !row.folded;
    let mut widths = vec![0usize; columns];
    let delimiter_width = measured
        .iter()
        .filter(|row| !row.folded)
        .flat_map(|r| r.delimiters.iter())
        .map(|d| measure_width(d, settings.width))
        .max()
        .unwrap_or(1);
    let gap = settings.spaces_before + delimiter_width + settings.spaces_after;
    for row in measured.iter().filter(ordinary) {
        let mut column = 0;
        for cell in row.cells.iter() {
            if cell.span == 1 && cell.measure {
                widths[column] = widths[column].max(cell.width);
            }
            column += cell.span;
        }
    }
    if settings.dont_measure_largest {
        let maxima = widths.clone();
        widths.fill(0);
        for row in measured.iter().filter(ordinary) {
            let mut column = 0;
            for cell in row.cells.iter() {
                if cell.span == 1 && cell.measure && cell.width < maxima[column] {
                    widths[column] = widths[column].max(cell.width);
                }
                column += cell.span;
            }
        }
    }
    let mut decimal_widths = Vec::new();
    if settings.numbers != Numbers::Preserve {
        decimal_widths.resize(columns, (0, 0));
        for row in measured.iter().filter(ordinary) {
            let mut column = 0;
            for cell in row.cells.iter() {
                if let Some(left) = cell.decimal_at
                    && cell.measure
                    && (!settings.dont_measure_largest || cell.width <= widths[column])
                {
                    let (before, after) = &mut decimal_widths[column];
                    *before = (*before).max(left);
                    *after = (*after).max(cell.width - left);
                }
                column += cell.span;
            }
        }
        for (width, (left, right)) in widths.iter_mut().zip(&decimal_widths) {
            *width = (*width).max(left + right);
        }
    }
    let allow_overflow = overflow_span == Some(columns)
        && measured
            .iter()
            .filter(ordinary)
            .any(|row| !row.delimiters.is_empty());
    for row in measured.iter().filter(ordinary) {
        if allow_overflow && row.cells.len() == 1 && row.columns == columns {
            continue;
        }
        let mut column = 0;
        for cell in row.cells.iter() {
            let span = cell.span;
            if span > 1 && cell.measure {
                let covered = &mut widths[column..column + span];
                let available = covered.iter().sum::<usize>() + gap * (span - 1);
                if cell.width > available {
                    let extra = cell.width - available;
                    for (index, width) in covered.iter_mut().enumerate() {
                        *width += extra / span + usize::from(index < extra % span);
                    }
                }
            }
            column += span;
        }
    }
    ColumnWidths {
        widths,
        decimal_widths,
        gap,
        delimiter_width,
    }
}
struct ColumnWidths {
    widths: Vec<usize>,
    decimal_widths: Vec<(usize, usize)>,
    gap: usize,
    delimiter_width: usize,
}
struct SectionWriter<'source, 'layout> {
    condition_limit: Option<(usize, &'layout [String])>,
    single_empty_gap: bool,
    math_grid: bool,
    header_wrap: Option<&'layout full_span::Layout>,
    opaque: &'layout [Range<usize>],
    declared_column_types: &'layout column_spec::DeclaredTypes,
    overflow_span: Option<usize>,
    source: &'source str,
    settings: &'layout AlignmentConfig,
    children: &'layout [(Range<usize>, String)],
    input: AlignmentInput,
    nested_alignment: bool,
    tab_width: usize,
    fold: Option<&'layout RowFold>,
    label_layout: Option<equation_labels::Layout<'layout>>,
    math_cells: Option<&'layout MathCells<'layout>>,
}

struct SectionIndent {
    base: Option<usize>,
    hanging: Option<usize>,
    leading_padding: bool,
}
impl SectionIndent {
    fn apply(&self, measured: &mut [MeasuredRow], tab_width: usize) {
        let Self {
            base: base_indent,
            hanging: hanging_indent,
            leading_padding: first_column_has_leading_padding,
        } = *self;
        for row in measured.iter_mut().filter(|row| {
            row.eligible() && row.cells.first().is_some_and(|cell| cell.text.is_empty())
        }) {
            if row.starts_physical_line {
                if let Some(base) = base_indent {
                    set_trailing_indent(&mut row.prefix, base, tab_width);
                }
            } else {
                let end = row.prefix.trim_end_matches([' ', '\t']).len();
                if end < row.prefix.len() {
                    row.prefix.to_mut().truncate(end);
                }
            }
        }
        if let Some(base) = hanging_indent {
            for row in measured
                .iter_mut()
                .filter(|row| row.eligible() && row.starts_physical_line)
            {
                set_trailing_indent(&mut row.prefix, base, tab_width);
            }
        }
        // Right padding in the first column shares the physical indentation prefix.
        // Recover the common base indentation so reformatting does not accumulate it.
        if first_column_has_leading_padding {
            let base = measured
                .iter()
                .filter(|r| r.eligible() && r.starts_physical_line)
                .map(|r| trailing_indent_width(&r.prefix, tab_width))
                .min()
                .unwrap_or(0);
            for row in measured.iter_mut().filter(|r| r.eligible()) {
                if row.starts_physical_line {
                    set_trailing_indent(&mut row.prefix, base, tab_width);
                } else {
                    let end = row.prefix.trim_end_matches([' ', '\t']).len();
                    // Whitespace separates a bracketed first cell from a tight
                    // trailing header option. Keep that token boundary while
                    // discarding any padding left by a previous alignment pass.
                    let separator = row.prefix.len() > end
                        && row
                            .cells
                            .first()
                            .is_some_and(|cell| cell.text.starts_with('['));
                    if end < row.prefix.len() {
                        row.prefix.to_mut().truncate(end);
                    }
                    if separator {
                        row.prefix.to_mut().push(' ');
                    }
                }
            }
        }
    }
}

fn cell_justification(settings: &AlignmentConfig, cell: &MeasuredCell) -> Justification {
    if settings.justification == Justification::Columns {
        cell.justification.unwrap_or(Justification::Left)
    } else {
        settings.justification
    }
}

struct SectionGrid {
    single_empty_gap: bool,
    sizes: ColumnWidths,
    columns: usize,
    indent: SectionIndent,
    last_data: Option<usize>,
    compact_empty: bool,
    break_target: Option<usize>,
}

impl SectionGrid {
    fn missing_width(&self, filled: usize) -> usize {
        self.sizes.widths[filled..].iter().sum::<usize>() + self.sizes.gap * (self.columns - filled)
            - self.saved_spaces(filled.saturating_sub(1).max(1), self.columns - 1)
    }

    fn saved_spaces(&self, start: usize, end: usize) -> usize {
        if !self.single_empty_gap || start >= end {
            return 0;
        }
        self.sizes.widths[start..end]
            .iter()
            .filter(|&&width| width == 0)
            .count()
    }

    fn delimiter_spaces(
        &self,
        column: usize,
        row: &MeasuredRow,
        settings: &AlignmentConfig,
    ) -> (usize, usize) {
        let widths = &self.sizes.widths;
        let empty = |index: usize| {
            index > 0
                && widths.get(index) == Some(&0)
                && row
                    .cells
                    .get(index)
                    .is_some_and(|cell| cell.text.is_empty())
        };
        (
            if (self.compact_empty || self.single_empty_gap) && empty(column) {
                0
            } else {
                settings.spaces_before
            },
            if self.compact_empty
                && empty(column + 1)
                && !(self.single_empty_gap && column + 2 < self.columns)
            {
                0
            } else {
                settings.spaces_after
            },
        )
    }

    fn aligns_break(&self, row: &MeasuredRow, settings: &AlignmentConfig) -> bool {
        row.has_row_break()
            && match settings.row_terminators {
                RowTerminators::Preserve => false,
                RowTerminators::ExceptLast => Some(row.original.start) != self.last_data,
                RowTerminators::All | RowTerminators::WithContent => true,
            }
    }

    fn delimiter_overflows(
        &self,
        row: &MeasuredRow,
        math: &MathCells,
        settings: &AlignmentConfig,
        indent: usize,
    ) -> bool {
        let widths = &self.sizes.widths;
        let delimiter_width = self.sizes.delimiter_width;
        let mut end = indent;
        row.cells
            .iter()
            .zip(row.delimiters.iter())
            .enumerate()
            .any(|(index, (cell, _))| {
                let (before, after) = self.delimiter_spaces(index, row, settings);
                end += cell.width.max(widths.get(index).copied().unwrap_or(0))
                    + before
                    + delimiter_width
                    + after;
                end > math.columns
            })
    }
}

impl<'source> SectionWriter<'source, '_> {
    fn write_rows(
        &self,
        measured: &mut [MeasuredRow<'source, '_>],
        selected: Option<&dyn Fn(Range<usize>) -> bool>,
    ) -> BodyEdits {
        let last_data = measured
            .iter()
            .rfind(|row| row.eligible())
            .map(|row| row.original.start);
        let mut output = RowOutput {
            start: measured.first().map_or(0, |row| row.original.start),
            ..RowOutput::default()
        };
        let end = measured.last().map_or(0, |row| row.original.end);
        for section in measured.split_inclusive_mut(|row| row.ends_section) {
            self.write_section(section, selected, last_data, &mut output);
        }
        output.finish(end);
        output.edits
    }

    fn write_section(
        &self,
        section: &mut [MeasuredRow<'source, '_>],
        selected: Option<&dyn Fn(Range<usize>) -> bool>,
        last_data: Option<usize>,
        output: &mut RowOutput,
    ) {
        if let Some(selected) = selected {
            let included = |row: &MeasuredRow| {
                selected(
                    row.cells
                        .first()
                        .map_or(row.original.start, |cell| cell.source.start)
                        ..row.original.end,
                )
            };
            // Right/center justification pads before the first cell. Recover
            // the structural indent from the complete, already aligned group.
            let indent = self.indentation(section);
            if indent.leading_padding {
                indent.apply(section, self.tab_width);
            }
            for run in section.chunk_by_mut(|a, b| included(a) == included(b)) {
                if included(&run[0]) {
                    self.write(run, last_data, output);
                } else {
                    for row in run {
                        output.preserve(self.source, row.original.clone(), self.children, false);
                    }
                }
            }
        } else {
            self.write(section, last_data, output);
        }
    }

    fn prepare_rows(&self, measured: &mut [MeasuredRow], columns: usize) {
        let Self {
            settings,
            fold,
            tab_width,
            ..
        } = *self;
        if settings.short_rows == ShortRows::Preserve {
            for row in measured.iter_mut() {
                if row.columns < columns {
                    row.preserve();
                }
            }
        }
        if let Some(fold) = fold
            && measured
                .iter()
                .any(|r| r.eligible() && !r.starts_physical_line)
        {
            let indent = format!("{}{}", fold.environment_indent, fold.unit);
            let width = trailing_indent_width(&indent, tab_width);
            if measured.iter().any(|row| {
                row.eligible()
                    && !row.starts_physical_line
                    && row.natural_width(settings, width) > fold.limit
            }) {
                for row in measured.iter_mut().filter(|row| {
                    row.eligible() && !row.starts_physical_line && row.prefix.trim().is_empty()
                }) {
                    row.prefix = format!("{}{indent}", fold.newline).into();
                    row.starts_physical_line = true;
                }
            }
        }
    }

    fn indentation(&self, measured: &[MeasuredRow]) -> SectionIndent {
        let Self {
            settings,
            source,
            input,
            math_cells,
            fold,
            tab_width,
            ..
        } = *self;
        let first_column_has_leading_padding = measured
            .iter()
            .filter(|row| row.eligible())
            .filter_map(|row| row.cells.first())
            .any(|cell| {
                matches!(
                    cell_justification(settings, cell),
                    Justification::Right | Justification::Center
                )
            });
        // Leading whitespace in an empty first cell includes alignment padding.
        // Same-line logical rows have no indentation prefix. Physical rows recover
        // their indentation from a row whose first cell contains actual content.
        let content_indent = measured
            .iter()
            .filter(|row| {
                row.eligible()
                    && row.starts_physical_line
                    && row.cells.first().is_some_and(|cell| !cell.text.is_empty())
            })
            .map(|row| trailing_indent_width(&row.prefix, tab_width))
            .min();
        // A first row beside the opening token establishes a hanging column for
        // subsequent physical rows. Other same-line logical rows keep their layout.
        let hanging_indent = measured
            .iter()
            .find(|row| row.eligible())
            .filter(|row| {
                !row.starts_physical_line
                    && row.cells.first().is_some_and(|cell| {
                        !cell.text.contains('\n')
                            && (!cell.text.is_empty() || !row.delimiters.is_empty())
                    })
                    && measured
                        .iter()
                        .any(|row| row.eligible() && row.starts_physical_line)
            })
            .map(|row| {
                let prefix = if first_column_has_leading_padding
                    || row.cells.first().is_some_and(|cell| cell.text.is_empty())
                {
                    0
                } else {
                    row.prefix.len()
                };
                let end = row.original.start + prefix;
                let line = source[..end].rsplit('\n').next().unwrap_or("");
                measure_width(&line.replace('\t', &" ".repeat(tab_width)), settings.width)
            });
        let base_indent = hanging_indent.or(content_indent).or_else(|| {
            if input == AlignmentInput::Aligned
                && math_cells.is_some()
                && let Some(fold) = fold
            {
                let structural = trailing_indent_width(&fold.environment_indent, tab_width)
                    + trailing_indent_width(&fold.unit, tab_width);
                if measured
                    .iter()
                    .filter(|row| row.eligible() && row.starts_physical_line)
                    .all(|row| {
                        let actual = trailing_indent_width(&row.prefix, tab_width);
                        (structural..=structural + settings.spaces_before).contains(&actual)
                    })
                {
                    return Some(structural);
                }
            }
            if input == AlignmentInput::Indented {
                measured
                    .iter()
                    .filter(|row| row.eligible() && row.starts_physical_line)
                    .map(|row| trailing_indent_width(&row.prefix, tab_width))
                    .min()
            } else {
                None
            }
        });
        SectionIndent {
            base: base_indent,
            hanging: hanging_indent,
            leading_padding: first_column_has_leading_padding,
        }
    }

    fn grid(
        &self,
        measured: &[MeasuredRow],
        columns: usize,
        indent: SectionIndent,
        last_data: Option<usize>,
    ) -> SectionGrid {
        let Self {
            settings,
            fold,
            tab_width,
            math_cells,
            ..
        } = *self;
        let ordinary = |row: &&MeasuredRow<'_, '_>| row.eligible() && !row.folded;
        let columns = if fold.is_some() {
            measured
                .iter()
                .filter(ordinary)
                .map(|row| row.columns)
                .max()
                .unwrap_or(0)
        } else {
            columns
        };
        let sizes = measure_columns(measured, settings, columns, self.overflow_span);
        let widths = &sizes.widths;
        let gap = sizes.gap;
        let compact_empty = math_cells.is_some_and(|math| {
            widths.iter().skip(1).any(|&width| width == 0)
                && measured.iter().filter(ordinary).any(|row| {
                    trailing_indent_width(&row.prefix, tab_width)
                        + widths.iter().take(row.columns).sum::<usize>()
                        + gap * row.delimiters.len()
                        + row.tail_width(settings)
                        > math.columns
                })
        });
        let mut grid = SectionGrid {
            single_empty_gap: self.single_empty_gap,
            sizes,
            columns,
            indent,
            last_data,
            compact_empty,
            break_target: None,
        };
        grid.break_target = fold.and_then(|_| {
            measured
                .iter()
                .filter(ordinary)
                .find(|row| grid.aligns_break(row, settings) && row.starts_physical_line)
                .map(|row| {
                    trailing_indent_width(&row.prefix, tab_width)
                        + grid.sizes.widths.iter().sum::<usize>()
                        + gap * columns.saturating_sub(1)
                        - grid.saved_spaces(1, columns.saturating_sub(1))
                        + settings.spaces_before_row_break
                })
        });
        grid
    }

    fn write_cells(
        &self,
        row: &MeasuredRow,
        grid: &SectionGrid,
        has_labels: bool,
        output: &mut String,
    ) -> Option<usize> {
        let Self {
            settings,
            tab_width,
            math_cells,
            ..
        } = *self;
        let ColumnWidths {
            widths,
            decimal_widths,
            gap,
            ..
        } = &grid.sizes;
        let gap = *gap;
        let base_indent = grid.indent.base;
        let math = math_cells.filter(|_| row.starts_physical_line && !row.delimiters.is_empty());
        let indent = trailing_indent_width(&row.prefix, tab_width);
        let align_row_break = grid.aligns_break(row, settings);
        let tail = row.tail_width(settings);
        let mut formula_end = None;
        let label_width = row
            .equation_label
            .map_or(0, |label| 1 + measure_width(label.text, settings.width));
        let mut column = 0;
        for (i, cell) in row.cells.iter().enumerate() {
            let span = cell.span;
            // Without a nonempty physical first cell, its indentation cannot
            // be separated from existing column padding. Keep that prefix and
            // avoid generating more first-column padding on each pass.
            let preserve_empty_prefix =
                i == 0 && row.starts_physical_line && cell.text.is_empty() && base_indent.is_none();
            let target = widths[column..column + span].iter().sum::<usize>() + gap * (span - 1);
            let cell_justification = cell_justification(settings, cell);
            let multiline_math =
                self.math_grid && row.columns == 1 && !cell.measure && cell.text.contains('\n');
            let pad_cell = !preserve_empty_prefix
                && !multiline_math
                && (i < row.delimiters.len()
                    || align_row_break
                    || settings.justification == Justification::Columns
                        && cell_justification != Justification::Left);
            let pad = target.saturating_sub(cell.width);
            let line_width = |text: &str| {
                let line = text.rsplit('\n').next().unwrap_or_default();
                match settings.width {
                    Width::Display => wrap::display_width(line, 0, tab_width),
                    Width::Graphemes => measure_width(line, settings.width),
                }
            };
            let nested_column = (self.math_grid
                && pad_cell
                && row.starts_physical_line
                && !cell.relative_lines
                && cell.text.contains('\n')
                && cell.text.contains(r"\begin{")
                && syntax::overlaps(&cell.source, self.opaque))
            .then(|| line_width(output));
            let decimal = decimal_widths.get(column).map_or(0, |pair| pair.0);
            let (before_pad, after_pad) = cell.padding(cell_justification, pad, decimal);
            if pad_cell {
                output.extend(std::iter::repeat_n(' ', before_pad));
            }
            if let Some(math) =
                math.filter(|math| !cell.relative_lines && (i == 0 || !math.first_column_only))
            {
                let reserved = if i + 1 == row.cells.len() {
                    tail + label_width
                } else {
                    gap
                };
                math.write(cell, output, reserved, indent, usize::MAX);
            } else {
                cell.write_text(output, tab_width);
            }
            if has_labels && i + 1 == row.cells.len() {
                formula_end = Some(output.len());
            }
            // A final cell without an aligned row terminator has no following
            // delimiter to position. Preserve its existing suffix without
            // adding center padding that would grow again on the next pass.
            if pad_cell && (i < row.delimiters.len() || align_row_break) {
                let after_pad = nested_column.map_or(after_pad, |start| {
                    (start + target).saturating_sub(line_width(output))
                });
                output.extend(std::iter::repeat_n(' ', after_pad));
            }
            self.write_delimiter(row, i, column, grid, preserve_empty_prefix, output);
            column += span;
        }
        formula_end
    }

    fn write_delimiter(
        &self,
        row: &MeasuredRow,
        i: usize,
        column: usize,
        grid: &SectionGrid,
        preserve_empty_prefix: bool,
        output: &mut String,
    ) {
        let Self {
            settings,
            input,
            tab_width,
            nested_alignment,
            ..
        } = *self;
        let SectionGrid {
            columns,
            indent:
                SectionIndent {
                    base: base_indent,
                    hanging: hanging_indent,
                    ..
                },
            ..
        } = *grid;
        let ColumnWidths {
            widths,
            delimiter_width,
            ..
        } = &grid.sizes;
        let cell = &row.cells[i];
        if let Some(delimiter) = row.delimiters.get(i) {
            let (before, after) = grid.delimiter_spaces(i, row, settings);
            let before = if input != AlignmentInput::Original
                && base_indent.is_some()
                && nested_alignment
                && hanging_indent.is_none()
                && i == 0
                && cell.text.is_empty()
                && widths[column] == 0
            {
                0
            } else if preserve_empty_prefix {
                before.saturating_sub(trailing_indent_width(&row.prefix, tab_width))
            } else {
                before
            };
            output.extend(std::iter::repeat_n(' ', before));
            let delimiter_pad =
                delimiter_width.saturating_sub(measure_width(delimiter, settings.width));
            let (before_pad, after_pad) = match settings.delimiter_justification {
                Justification::Right => (delimiter_pad, 0),
                Justification::Center => (delimiter_pad / 2, delimiter_pad - delimiter_pad / 2),
                _ => (0, delimiter_pad),
            };
            output.extend(std::iter::repeat_n(' ', before_pad));
            output.push_str(delimiter);
            output.extend(std::iter::repeat_n(' ', after_pad));
            output.extend(std::iter::repeat_n(' ', after));
        } else if row.has_row_break() {
            if grid.aligns_break(row, settings) && row.columns < columns {
                let missing_width = grid.missing_width(row.columns);
                output.extend(std::iter::repeat_n(' ', missing_width));
            }
            let before = if preserve_empty_prefix {
                settings
                    .spaces_before_row_break
                    .saturating_sub(trailing_indent_width(&row.prefix, tab_width))
            } else {
                settings.spaces_before_row_break
            };
            output.extend(std::iter::repeat_n(' ', before));
        }
    }

    fn finish_row(
        &self,
        row: &MeasuredRow<'source, '_>,
        math: Option<&MathCells>,
        formula_end: Option<usize>,
        labels: Option<&mut equation_labels::Labels<'source>>,
        align_row_break: bool,
        output: &mut String,
    ) {
        let Self {
            settings,
            tab_width,
            fold,
            ..
        } = *self;
        let tail = row.tail_width(settings);
        if let Some(math) = math
            && row.has_row_break()
        {
            let line = output.rsplit('\n').next().unwrap_or("");
            let max = math
                .columns
                .min(fold.map_or(usize::MAX, |layout| layout.limit));
            if wrap::display_width(line, 0, tab_width)
                + tail.saturating_sub(settings.spaces_before_row_break)
                > max
            {
                let end = output.trim_end_matches(' ').len();
                output.truncate(end);
                output.extend(std::iter::repeat_n(' ', settings.spaces_before_row_break));
            }
        }
        if let (Some(labels), Some(end)) = (labels, formula_end) {
            let formula_end = end.min(output.len());
            labels.record(
                output,
                formula_end,
                row,
                align_row_break,
                settings,
                tab_width,
            );
        }
        if settings.row_terminators == RowTerminators::WithContent && row.has_row_break() {
            let (terminator, tail) = row.suffix.split_at(row.terminator_length);
            output.push_str(terminator);
            let content = tail.trim_start_matches([' ', '\t']);
            if !content.is_empty() && !content.starts_with(['\r', '\n']) {
                output.extend(std::iter::repeat_n(' ', settings.spaces_after_row_break));
                output.push_str(content);
            } else {
                output.push_str(tail);
            }
        } else {
            output.push_str(row.suffix);
        }
    }

    fn prepare_grid(
        &self,
        measured: &mut [MeasuredRow<'source, '_>],
        columns: usize,
        last_data: Option<usize>,
    ) -> (SectionGrid, Option<equation_labels::Labels<'source>>) {
        let Self {
            source,
            settings,
            fold,
            math_cells,
            tab_width,
            label_layout,
            ..
        } = *self;
        let contains_last_row = measured
            .last()
            .is_some_and(|row| last_data.is_some_and(|pos| pos < row.original.end));
        self.prepare_rows(measured, columns);
        let last_data = contains_last_row
            .then(|| measured.iter().rfind(|row| row.eligible()))
            .flatten()
            .map(|row| row.original.start);
        let indent = self.indentation(measured);
        indent.apply(measured, tab_width);
        if columns == 1
            && settings.wrap_rows != WrapRows::Cells
            && let Some(math) = math_cells
        {
            for row in measured.iter_mut().filter(|row| row.eligible()) {
                math.reflow_formula(row, settings, tab_width);
            }
        }
        if let Some(fold) = fold {
            for row in measured
                .iter_mut()
                .filter(|row| row.eligible() && row.starts_physical_line)
            {
                let indent = trailing_indent_width(&row.prefix, tab_width);
                row.folded |=
                    fold.fold_at_width && row.natural_width(settings, indent) > fold.limit;
            }
        }
        let multiline_formulas = (label_layout.is_some() || math_cells.is_some())
            && columns == 1
            && measured.iter().any(|row| {
                row.eligible()
                    && matches!(&*row.cells, [cell] if cell.text.contains('\n')
                        && cell_justification(settings, cell) == Justification::Right)
            });
        let labels = if multiline_formulas {
            for row in measured.iter_mut().filter(|row| row.eligible()) {
                if let [cell] = &mut *row.cells
                    && cell_justification(settings, cell) == Justification::Right
                    && let Some((first, _)) = cell.text.split_once('\n')
                {
                    cell.width = measure_width(first, settings.width);
                }
            }
            None
        } else {
            label_layout.and_then(|layout| layout.extract(measured, source, settings.width))
        };
        if let Some((limit, separators)) = self.condition_limit {
            self.align_conditions(source, measured, columns, limit, separators);
        }
        if columns == 2
            && settings.wrap_rows != WrapRows::Cells
            && let Some(math) = math_cells
            && math.align_pairs
        {
            math.reflow_pairs(measured, settings, tab_width);
        }
        let mut grid = self.grid(measured, columns, indent, last_data);
        if grid.columns > 1
            && settings.wrap_rows != WrapRows::Cells
            && let Some(math) = math_cells
        {
            let mut changed = false;
            for row in measured
                .iter_mut()
                .filter(|row| row.eligible() && !row.folded)
            {
                changed |= math.reflow_short_row(row, &grid, settings, tab_width);
            }
            if changed {
                grid = self.grid(measured, columns, grid.indent, last_data);
            }
        }
        (grid, labels)
    }

    fn write(
        &self,
        measured: &mut [MeasuredRow<'source, '_>],
        last_data: Option<usize>,
        rendered: &mut RowOutput,
    ) {
        let Self {
            source,
            settings,
            children,
            fold,
            math_cells,
            tab_width,
            ..
        } = *self;
        let columns = measured
            .iter()
            .filter(|r| r.eligible())
            .map(|r| r.columns)
            .max()
            .unwrap_or(0);
        if columns == 0 {
            for row in measured {
                rendered.preserve(source, row.original.clone(), children, false);
            }
            return;
        }
        let (grid, mut labels) = self.prepare_grid(measured, columns, last_data);
        let plans = fold
            .filter(|layout| layout.adaptive)
            .map(|layout| adaptive::plan(measured, self, &grid, layout))
            .unwrap_or_default();
        for (index, row) in measured.iter().enumerate() {
            if !row.eligible() {
                rendered.preserve(source, row.original.clone(), children, labels.is_some());
                continue;
            }
            let output = &mut rendered.text;
            output.push_str(&row.prefix);
            let math =
                math_cells.filter(|_| row.starts_physical_line && !row.delimiters.is_empty());
            let indent = trailing_indent_width(&row.prefix, tab_width);
            let align_row_break = grid.aligns_break(row, settings);
            let delimiter_overflows =
                math.is_some_and(|math| grid.delimiter_overflows(row, math, settings, indent));
            let formula_end = if let Some(header) = self
                .header_wrap
                .and_then(|layout| layout.wrap(row, self, columns))
            {
                output.push_str(&header);
                output.extend(std::iter::repeat_n(' ', settings.spaces_before_row_break));
                None
            } else if let Some(Some(plan)) = plans.get(index) {
                plan.write(row, settings, align_row_break, output);
                None
            } else if let Some(fold) =
                fold.filter(|_| row.folded || delimiter_overflows && row.equation_label.is_none())
            {
                fold.write(
                    row,
                    settings,
                    tab_width,
                    grid.break_target.filter(|_| align_row_break),
                    math,
                    output,
                );
                None
            } else {
                self.write_cells(row, &grid, labels.is_some(), output)
            };
            self.finish_row(
                row,
                math_cells.filter(|_| row.starts_physical_line),
                formula_end,
                labels.as_mut(),
                align_row_break,
                output,
            );
        }
        if let Some(labels) = labels {
            labels.write(
                &mut rendered.text,
                settings,
                math_cells.map(|math| math.newline),
            );
        }
    }
}

impl MeasuredRow<'_, '_> {
    const fn has_row_break(&self) -> bool {
        self.terminator_length != 0
    }
    fn eligible(&self) -> bool {
        self.role == RowRole::AlignedData
    }
    fn data_row(&self) -> bool {
        self.role != RowRole::Structural
    }
    fn preserve(&mut self) {
        if self.eligible() {
            self.role = RowRole::PreservedData;
        }
    }
    fn tail_width(&self, settings: &AlignmentConfig) -> usize {
        if self.has_row_break() {
            settings.spaces_before_row_break
                + measure_width(self.suffix.lines().next().unwrap_or(""), settings.width)
        } else {
            0
        }
    }

    fn natural_width(&self, settings: &AlignmentConfig, indent: usize) -> usize {
        let mut col = indent;
        let mut widest = 0;
        for (i, cell) in self.cells.iter().enumerate() {
            if let Some((first, rest)) = cell.text.split_once('\n') {
                widest = widest.max(col + measure_width(first, settings.width));
                let anchor = if cell.relative_lines { col } else { 0 };
                for line in rest.split('\n') {
                    col = anchor + measure_width(line, settings.width);
                    widest = widest.max(col);
                }
            } else {
                col += cell.width;
            }
            if let Some(delimiter) = self.delimiters.get(i) {
                col += settings.spaces_before
                    + measure_width(delimiter, settings.width)
                    + settings.spaces_after;
            }
        }
        if self.has_row_break() {
            col += settings.spaces_before_row_break
                + measure_width(&self.suffix[..self.terminator_length], settings.width);
        }
        widest.max(col)
    }
}

impl MeasuredCell<'_> {
    fn padding(&self, alignment: Justification, pad: usize, decimal: usize) -> (usize, usize) {
        let before = match (self.decimal_at, alignment) {
            (Some(left), _) => decimal.saturating_sub(left).min(pad),
            (_, Justification::Right) => pad,
            (_, Justification::Center) => pad / 2,
            _ => 0,
        };
        (before, pad - before)
    }

    fn write_text(&self, output: &mut String, tab_width: usize) {
        if !self.relative_lines {
            output.push_str(&self.text);
            return;
        }
        // Column padding is known only after measuring all rows.
        let line = output.rsplit('\n').next().unwrap_or_default();
        let anchor = wrap::display_width(line, 0, tab_width.max(1));
        for (index, part) in self.text.split_inclusive('\n').enumerate() {
            if index > 0 {
                output.extend(std::iter::repeat_n(' ', anchor));
            }
            output.push_str(part);
        }
    }
}

impl RowFold {
    fn write(
        &self,
        row: &MeasuredRow<'_, '_>,
        settings: &AlignmentConfig,
        tab_width: usize,
        target: Option<usize>,
        math: Option<&MathCells<'_>>,
        output: &mut String,
    ) {
        let indent = &row.prefix[row.prefix.trim_end_matches([' ', '\t']).len()..];
        let base = trailing_indent_width(indent, tab_width);
        if let Some(math) = math {
            math.write(&row.cells[0], output, 0, base, self.limit);
        } else {
            row.cells[0].write_text(output, tab_width);
        }
        for (i, (delimiter, cell)) in row.delimiters.iter().zip(&row.cells[1..]).enumerate() {
            if i != 0 || !row.cells[0].text.is_empty() {
                output.push_str(self.newline);
                output.push_str(indent);
                output.push_str(&self.unit);
            }
            output.push_str(delimiter);
            if !cell.text.is_empty() {
                output.extend(std::iter::repeat_n(' ', settings.spaces_after));
                if let Some(math) = math.filter(|math| !math.first_column_only) {
                    math.write(
                        cell,
                        output,
                        if i + 2 == row.cells.len() {
                            row.tail_width(settings)
                        } else {
                            0
                        },
                        base,
                        self.limit,
                    );
                } else if cell.table_math
                    && let Some(text) = table_cells::layout(
                        &cell.text,
                        indent,
                        self,
                        settings.spaces_after,
                        tab_width,
                    )
                {
                    output.push_str(&text);
                } else {
                    cell.write_text(output, tab_width);
                }
            }
        }
        if row.has_row_break() {
            let line = output.rsplit('\n').next().unwrap_or("");
            let current = measure_width(line, settings.width)
                + line.bytes().filter(|&b| b == b'\t').count() * tab_width.saturating_sub(1);
            let suffix = row.suffix.lines().next().unwrap_or("");
            let pad = target
                .filter(|_| !self.natural_terminator)
                .filter(|t| t + measure_width(suffix, settings.width) <= self.limit)
                .map_or(0, |t| t.saturating_sub(current))
                .max(settings.spaces_before_row_break);
            output.extend(std::iter::repeat_n(' ', pad));
        }
    }
}

fn align_matrix_numbers(rows: &mut [MeasuredRow<'_, '_>]) {
    let Some(first) = rows.iter().find(|row| row.data_row()) else {
        return;
    };
    let columns = first.cells.len();
    let mut counts = vec![Some(0usize); columns];
    for row in rows.iter().filter(|row| row.data_row()) {
        if !row.eligible() || row.cells.len() != columns || row.columns != columns {
            return;
        }
        for (count, cell) in counts.iter_mut().zip(row.cells.iter()) {
            let text = cell.text.as_ref();
            if count.is_none() || matrix_placeholder(text) {
                continue;
            }
            if !cell.measure
                || cell.justification.is_some()
                || text.ends_with('.')
                || text.contains(['e', 'E', '('])
                || decimal_anchor(text, &['.']).is_none()
            {
                *count = None;
            } else if let Some(value) = count {
                *value += 1;
            }
        }
    }
    for row in rows.iter_mut().filter(|row| row.eligible()) {
        for (&count, cell) in counts.iter().zip(row.cells.iter_mut()) {
            if count.is_some_and(|n| n >= 2) && !matrix_placeholder(&cell.text) {
                cell.justification = Some(Justification::Right);
                cell.decimal_at = Some(cell.text.find('.').unwrap_or(cell.width));
            }
        }
    }
}

fn matrix_placeholder(text: &str) -> bool {
    matches!(
        text,
        "" | "..."
            | r"\dots"
            | r"\ldots"
            | r"\cdots"
            | r"\vdots"
            | r"\ddots"
            | r"\iddots"
            | r"\dotsb"
            | r"\dotsc"
            | r"\dotsi"
            | r"\dotsm"
            | r"\dotso"
    )
}

fn decimal_anchor(text: &str, marker: &[char]) -> Option<usize> {
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let mut mantissa = unsigned;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if let Some((base, exponent)) = mantissa.split_once(['e', 'E']) {
        if !digits(exponent.strip_prefix(['+', '-']).unwrap_or(exponent)) {
            return None;
        }
        mantissa = base;
    }
    if let Some((base, uncertainty)) = mantissa.split_once('(') {
        if !digits(uncertainty.strip_suffix(')')?) {
            return None;
        }
        mantissa = base;
    }
    let (whole, fraction) = mantissa.split_once(marker).unwrap_or((mantissa, ""));
    if (whole.is_empty() && fraction.is_empty())
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some(text.len() - unsigned.len() + whole.len())
}

pub(crate) fn measure_width(cell: &str, width: Width) -> usize {
    use unicode_segmentation::UnicodeSegmentation;
    // A delimiter follows the final physical line of a multiline cell.
    let final_line = cell
        .rsplit('\n')
        .next()
        .unwrap_or(cell)
        .trim_end_matches('\r');
    if width == Width::Graphemes && final_line.is_ascii() {
        return final_line.len();
    }
    match width {
        Width::Graphemes => final_line.graphemes(true).count(),
        Width::Display => UnicodeWidthStr::width(final_line),
    }
}

fn join_cell_lines(text: Cow<'_, str>, keep_annotation_lines: bool) -> Cow<'_, str> {
    let mut joined = String::with_capacity(text.len());
    for line in text.lines() {
        let line = line.trim_matches([' ', '\t']);
        if line.is_empty() || line.ends_with('\\') || line.contains("^^") {
            return text;
        }
        if !joined.is_empty() {
            if keep_annotation_lines && annotation_name(line).is_some() {
                return text;
            }
            joined.push(' ');
        }
        joined.push_str(line);
    }
    Cow::Owned(joined)
}

fn trailing_indent_width(prefix: &str, tab_width: usize) -> usize {
    prefix[prefix.trim_end_matches([' ', '\t']).len()..]
        .chars()
        .map(|character| if character == '\t' { tab_width } else { 1 })
        .sum()
}

fn set_trailing_indent(prefix: &mut Cow<'_, str>, target: usize, tab_width: usize) {
    if trailing_indent_width(prefix, tab_width) == target {
        return;
    }
    let start = prefix.trim_end_matches([' ', '\t']).len();
    let mut width = 0;
    let mut keep = 0;
    for character in prefix[start..].chars() {
        let next = if character == '\t' { tab_width } else { 1 };
        if width + next > target {
            break;
        }
        width += next;
        keep += character.len_utf8();
    }
    let prefix = prefix.to_mut();
    prefix.truncate(start + keep);
    prefix.extend(std::iter::repeat_n(' ', target - width));
}

fn contains_comment(text: &str, range: Range<usize>, opaque: &[Range<usize>]) -> bool {
    memchr::memchr_iter(b'%', &text.as_bytes()[range.clone()]).any(|relative| {
        let offset = range.start + relative;
        !syntax::is_protected(offset, opaque) && !syntax::is_escaped(text, offset)
    })
}

// Comments at the opening boundary are TeX trivia. Keep their complete
// lines in the row prefix so they neither add width nor lose their newline.
fn alignment_trivia_end(text: &str, range: Range<usize>, opaque: &[Range<usize>]) -> usize {
    let mut cursor = range.start;
    loop {
        while cursor < range.end && matches!(text.as_bytes()[cursor], b' ' | b'\t' | b'\r' | b'\n')
        {
            cursor += 1;
        }
        if cursor >= range.end
            || text.as_bytes()[cursor] != b'%'
            || syntax::is_protected(cursor, opaque)
            || syntax::is_escaped(text, cursor)
        {
            return cursor;
        }
        let Some(newline) = text[cursor + 1..range.end].find('\n') else {
            return cursor;
        };
        cursor += newline + 2;
    }
}

// An empty closing-boundary comment is emitted as a suffix of the final cell.
// Other cell comments remain protected: trimming their line ending could move
// an alignment delimiter into the comment.
fn final_cell_suffix_start(text: &str, range: Range<usize>, opaque: &[Range<usize>]) -> usize {
    let mut end = range.end;
    loop {
        let content_end = range.start + trim_cell_end(&text[range.start..end]).len();
        let Some(percent) = content_end
            .checked_sub(1)
            .filter(|offset| *offset >= range.start)
        else {
            return content_end;
        };
        if text.as_bytes()[percent] != b'%'
            || !text[content_end..end].contains('\n')
            || syntax::is_protected(percent, opaque)
            || syntax::is_escaped(text, percent)
        {
            return content_end;
        }
        let line_start = text[..percent].rfind('\n').map_or(0, |offset| offset + 1);
        if contains_comment(text, line_start..percent, opaque) {
            return content_end;
        }
        end = percent;
    }
}

fn trim_cell_end(text: &str) -> &str {
    let bytes = text.as_bytes();
    let mut end = text.len();
    while end > 0 && matches!(bytes[end - 1], b' ' | b'\t' | b'\r' | b'\n') {
        let mut slash_start = end - 1;
        while slash_start > 0 && bytes[slash_start - 1] == b'\\' {
            slash_start -= 1;
        }
        if (end - 1 - slash_start) % 2 == 1 {
            break;
        }
        end -= 1;
    }
    &text[..end]
}

fn multicolumn_span(text: &str) -> Option<usize> {
    let rest = text.strip_prefix("\\multicolumn")?;
    let rest = rest.trim_start();
    let body = rest.strip_prefix('{')?;
    let end = body.find('}')?;
    let span = body[..end].trim().parse::<usize>().ok()?;
    (1..=256).contains(&span).then_some(span)
}
