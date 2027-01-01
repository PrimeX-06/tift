//! Formats LaTeX and bibliography sources using a reusable [`CompiledConfig`].
//! Use [`format_input`] for a whole document or [`format_selection`] for a line selection.

#![forbid(unsafe_code)]

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
mod cache_retention;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
mod cli;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
mod config_io;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
mod git_changes;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
mod persistent_cache;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
mod project_cache;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
mod project_context;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
#[doc(hidden)]
pub use cli::run as run_cli;

pub mod alignment;
pub mod argument_layout;
/// Formatting, sorting, and optional cleanup of `BibTeX` entries.
pub mod bibtex;
pub mod code_layout;
pub mod config;
mod edit_plan;
mod expl3_semantics;
mod format_error;
mod format_output;
pub mod layout;
pub mod literal_expansion;
mod math_join;
pub mod math_layout;
mod name_filter;
mod packages;
mod parse_context;
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
mod playground;
pub mod ranges;
pub mod replacements;
pub mod syntax;
pub mod trace;
mod trivia;
pub mod wrap;

pub use config::{
    CompiledConfig, Config, ConfigError, EmbeddedConfig, EmbeddedFilecontents, FileKind,
    compile_config,
};
pub use format_error::FormatError;
pub use format_output::{Diagnostic, FormatOutput, Severity};
#[doc(inline)]
pub use layout::{DocumentInput, FormatReport, TraceLevel, format_input};
pub(crate) use packages::bst;
pub(crate) use packages::description;
pub(crate) use packages::docstrip;
pub(crate) use packages::easylist;
pub(crate) use packages::foreach;
pub(crate) use packages::ist;
pub(crate) use packages::pgfplots_table;
pub(crate) use packages::tikz;
pub(crate) use packages::tikz_scan;
pub use packages::tree_layout;
pub use ranges::{LineRangeError, LineRanges, format_selection};
pub(crate) use source::block_storage;
pub(crate) use source::lexical_index;
pub(crate) use source::semantic_index;
pub(crate) use source::source_analysis;
pub(crate) use source::source_document;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub(crate) use source::source_encoding;
pub use source::source_model;
pub use source::tex_cst;
mod source;
