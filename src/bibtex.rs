//! BibTeX layout with a dedicated value lexer.
//!
//! Defaults align assignments and collapse repeated spaces in ordinary literal
//! field values while preserving name case, field order and expression syntax.

use serde::{Deserialize, Serialize};
use std::borrow::Cow;

mod chinese_names;
mod cleanup;
mod compact_strings;
mod layout;
mod normalization;

pub use cleanup::CleanupConfig;
pub use layout::{format_bibtex, format_bibtex_detailed};
pub(crate) use layout::{format_embedded_filecontents, protected_ranges};

/// Case policy for BibTeX entry types and regular field names.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NameCase {
    /// Keep the source spelling.
    #[default]
    Preserve,
    /// Convert names to lowercase.
    Lower,
    /// Convert names to uppercase.
    Upper,
}

/// Delimiter policy for safe literal BibTeX values.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ValueDelimiters {
    /// Keep the source delimiters.
    #[default]
    Preserve,
    /// Use braces around safe literal pieces.
    Braces,
    /// Use quotes around safe literal pieces.
    Quotes,
}

/// BibTeX layout and sorting, with optional data edits in `cleanup`.
#[expect(
    clippy::struct_excessive_bools,
    reason = "The switches represent independent formatter and cleanup controls in the public config schema."
)]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct BibtexConfig {
    /// Normalize assignment layout. Field alignment also requires `align_fields`.
    pub normalize: bool,
    /// `preserve`, `lower`, or `upper` for entry types and regular field names.
    pub name_case: NameCase,
    /// Align regular field assignments while normalizing.
    pub align_fields: bool,
    /// Separate regular entries with a blank line when blank lines are allowed.
    pub separate_entries: bool,
    /// Keep short, single-literal string definitions on one line.
    pub compact_strings: bool,
    /// Wrap literal author and editor lists at `wrap.columns`.
    pub wrap_name_lists: bool,
    /// Wrap literal keyword lists at `wrap.columns`.
    pub wrap_keyword_lists: bool,
    /// Wrap literal related-key lists at `wrap.columns`.
    pub wrap_related_lists: bool,
    /// Wrap long literal values at `wrap.columns`.
    pub wrap_values: bool,
    /// `preserve`, `braces`, or `quotes`; applies only to safe literal value
    /// pieces.
    pub value_delimiters: ValueDelimiters,
    /// Empty preserves order; `canonical`, `alphabetical`, or a list of field
    /// names.
    pub field_order: Vec<String>,
    /// Split literal Chinese personal names into family and given names.
    pub normalize_chinese_names: bool,
    /// Use Mandarin pinyin for Han characters in name sorting criteria.
    pub pinyin_sort: bool,
    /// Sort consecutive regular entries without crossing definitions or comments.
    pub sort: bool,
    /// Citation `key` or field names; a leading `-` reverses that criterion.
    pub sort_by: Vec<String>,
    /// Compare bibliography sort values case sensitively when sorting is enabled.
    pub case_sensitive: bool,
    /// Optional data transformations, disabled by default.
    pub cleanup: CleanupConfig,
}

impl Default for BibtexConfig {
    fn default() -> Self {
        Self {
            normalize: true,
            name_case: NameCase::Preserve,
            align_fields: true,
            separate_entries: true,
            compact_strings: true,
            wrap_name_lists: false,
            wrap_keyword_lists: false,
            wrap_related_lists: false,
            wrap_values: false,
            value_delimiters: ValueDelimiters::Preserve,
            field_order: Vec::new(),
            normalize_chinese_names: false,
            pinyin_sort: false,
            sort: false,
            sort_by: vec!["key".into()],
            case_sensitive: false,
            cleanup: CleanupConfig::default(),
        }
    }
}

impl BibtexConfig {
    fn name<'a>(&self, name: &'a str) -> Cow<'a, str> {
        match self.name_case {
            NameCase::Lower => Cow::Owned(name.to_ascii_lowercase()),
            NameCase::Upper => Cow::Owned(name.to_ascii_uppercase()),
            NameCase::Preserve => Cow::Borrowed(name),
        }
    }
}

/// Validate bibliography formatting and cleanup settings.
///
/// # Errors
/// Returns a description of the first invalid setting, such as an unknown
/// delimiter mode, a repeated field-order name, or a zero author limit.
pub fn validate(config: &BibtexConfig) -> Result<(), String> {
    normalization::validate(config)?;
    cleanup::validate(&config.cleanup)
}
