//! Formats LaTeX and bibliography sources using a reusable [`CompiledConfig`].
//! Use [`format()`] for a whole document or [`format_ranges`] for a line selection.

#![forbid(unsafe_code)]

extern crate self as tift;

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
mod source_encoding;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
#[doc(hidden)]
pub use cli::run as run_cli;

pub mod alignment;
pub mod argument_layout;
pub mod bibtex;
mod block_storage;
mod bst;
pub mod code_layout;
pub mod config;
mod description;
mod docstrip;
mod easylist;
mod edit_plan;
mod foreach;
mod format_error;
mod format_output;
mod ist;
pub mod layout;
mod lexical_index;
pub mod literal_expansion;
pub mod math_layout;
mod name_filter;
#[path = "packages/package_support_registry.rs"]
mod packages;
mod parse_context;
mod pgfplots_table;
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
mod playground;
pub mod ranges;
pub mod replacements;
mod semantic_index;
mod source_analysis;
mod source_document;
pub mod source_model;
pub mod syntax;
mod tikz;
mod tikz_scan;
pub mod trace;
pub mod tree_layout;
mod trivia;
pub mod wrap;

pub(crate) use packages::{
    classes as class_environments, code as code_package_syntax, code_environments,
    commands as package_commands, documents as document_environments,
    environments as package_environments, equation_floats as additional_package_syntax,
    lua as luadraw_syntax, table_rules, tables as package_tables,
};

pub use config::{
    CompiledConfig, Config, ConfigError, EmbeddedConfig, EmbeddedFilecontents, FileKind,
    compile_config,
};
pub use format_error::FormatError;
pub use format_output::{Diagnostic, FormatOutput, Severity};
#[doc(inline)]
pub use layout::format_document as format;
pub use ranges::{LineRangeError, LineRanges, format_ranges};
