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
    /// Keep the original spelling.
    #[default]
    Preserve,
    /// Convert ASCII letters to lowercase.
    Lower,
    /// Convert ASCII letters to uppercase.
    Upper,
}

/// Delimiter policy for safe literal BibTeX values.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ValueDelimiters {
    /// Keep the original literal delimiters.
    #[default]
    Preserve,
    /// Enclose eligible literals in braces.
    Braces,
    /// Enclose eligible literals in double quotes.
    Quotes,
}

/// Literal lists eligible for wrapping in BibTeX fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WrapList {
    /// Author and editor names separated by `and`.
    Names,
    /// Keyword lists in the `keywords` field.
    Keywords,
    /// Lists of citation keys in the `related` field.
    Related,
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
    /// Case policy for entry types and regular field names.
    pub name_case: NameCase,
    /// Align field assignment operators within normalized entries.
    pub align_fields: bool,
    /// Separate regular entries with a blank line when blank lines are allowed.
    pub separate_entries: bool,
    /// Keep short, single-literal string definitions on one line.
    pub compact_strings: bool,
    /// Override `layout.columns` for wrapping and compact string definitions.
    pub columns: Option<usize>,
    /// Literal list types that may wrap between items.
    pub wrap_lists: Vec<WrapList>,
    /// Wrap eligible literal text and concatenated values to the configured width.
    pub wrap_values: bool,
    /// Delimiters for safe literal values.
    pub value_delimiters: ValueDelimiters,
    /// Empty preserves order; otherwise use `canonical`, `alphabetical`, or field names.
    pub field_order: Vec<String>,
    /// Split literal Chinese personal names into family and given names.
    pub normalize_chinese_names: bool,
    /// Use Mandarin pinyin for Han characters in name sorting criteria.
    pub pinyin_sort: bool,
    /// Sort consecutive regular entries without crossing definitions or comments.
    pub sort: bool,
    /// Citation `key` or field names; a leading `-` reverses that criterion.
    pub sort_by: Vec<String>,
    /// Distinguish letter case when comparing entry sort keys.
    pub case_sensitive: bool,
    /// Optional edits to bibliography data.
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
            columns: None,
            wrap_lists: Vec::new(),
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
    if let Some(columns) = config.columns
        && !(1..=1_000_000).contains(&columns)
    {
        return Err("bibtex.columns must be between 1 and 1000000".into());
    }
    normalization::validate(config)?;
    cleanup::validate(&config.cleanup)
}
