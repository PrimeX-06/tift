//! Built-in package metadata, grouped by grammar and registered in one place.
//!
//! Source declarations and explicit configuration are applied by the callers.
//! Provider order here preserves precedence between overlapping definitions.

/// Statically declared syntax and literal data prefixes; they may differ and cannot be inferred from each other.
#[derive(Clone, Copy)]
pub struct CommandSpec {
    pub signature: &'static str,
    pub data_prefix: &'static str,
}

#[derive(Clone, Copy)]
pub enum RegistrySemantics {
    /// Configuration records only the argument count and whether an optional argument exists.
    Counts,
    /// Configuration stores the complete argument signature.
    Signature,
    /// Register the argument count only when no earlier provider has registered it.
    CountsIfAbsent,
}

fn command_rule(spec: CommandSpec, semantics: RegistrySemantics) -> CommandRule {
    match semantics {
        RegistrySemantics::Signature => CommandRule {
            signature: Some(spec.signature.into()),
            ..Default::default()
        },
        RegistrySemantics::Counts | RegistrySemantics::CountsIfAbsent => CommandRule {
            arguments: Some(spec.signature.bytes().filter(|&slot| slot == b'm').count()),
            optional_arguments: spec.signature.contains('o'),
            ..Default::default()
        },
    }
}

fn register_command(
    commands: &mut BTreeMap<String, CommandRule>,
    name: &str,
    spec: CommandSpec,
    semantics: RegistrySemantics,
) {
    let rule = command_rule(spec, semantics);
    match semantics {
        RegistrySemantics::CountsIfAbsent => {
            commands.entry(name.into()).or_insert(rule);
        }
        RegistrySemantics::Counts | RegistrySemantics::Signature => {
            commands.insert(name.into(), rule);
        }
    }
}

macro_rules! metadata_from_lookup {
    ($lookup:ident) => {
        pub(super) fn is_metadata_command(name: &str) -> bool {
            $lookup(name).is_some()
        }
    };
}

// Keep compiled string matches on the hot path and generate registration from the same declarations to avoid scanning the rule table at runtime.
macro_rules! command_specs {
    ($vis:vis $lookup:ident, $rules:ty, $semantics:ident;
        $( $($name:literal)|+ => ($signature:literal, $data:literal) ),+ $(,)?) => {
        $vis fn $lookup(name: &str) -> Option<crate::packages::CommandSpec> {
            Some(match crate::syntax::unstarred(name) {
                $( $($name)|+ => crate::packages::CommandSpec {
                    signature: $signature,
                    data_prefix: $data,
                }, )+
                _ => return None,
            })
        }

        pub(super) fn add_command_rules(commands: &mut $rules) {
            $(
                for name in [$($name),+] {
                    crate::packages::register_command(
                        commands,
                        name,
                        crate::packages::CommandSpec {
                            signature: $signature,
                            data_prefix: $data,
                        },
                        crate::packages::RegistrySemantics::$semantics,
                    );
                }
            )+
        }
    };
}

pub(crate) use command_specs;

macro_rules! command_signatures {
    ($vis:vis $lookup:ident; $( $($name:literal)|+ => $signature:literal ),+ $(,)?) => {
        command_specs! {
            fixed_command_spec,
            std::collections::BTreeMap<String, crate::config::CommandRule>, Counts;
            $( $($name)|+ => ($signature, ""), )+
        }

        $vis fn $lookup(name: &str) -> Option<&'static str> {
            fixed_command_spec(name).map(|spec| spec.signature)
        }
    };
}

#[path = "foundation/argument_tables.rs"]
pub mod argument_tables;
#[path = "document/authoring/authoring.rs"]
pub mod authoring;
#[path = "graphics/circuits_timing.rs"]
pub mod circuits_timing;
#[path = "language/cjk.rs"]
pub mod cjk;
#[path = "document/classes.rs"]
pub mod classes;
#[path = "literal/code.rs"]
pub mod code;
#[path = "literal/code_algorithms.rs"]
pub mod code_algorithms;
#[path = "literal/code_environments.rs"]
pub mod code_environments;
#[path = "foundation/commands.rs"]
pub mod commands;
#[path = "context.rs"]
pub mod context;
#[path = "document/documents.rs"]
pub mod documents;
#[path = "foundation/environments.rs"]
pub mod environments;
#[path = "layout/equation_floats.rs"]
pub mod equation_floats;
#[path = "foundation/etoolbox.rs"]
pub mod etoolbox;
#[path = "language/expex.rs"]
pub mod expex;
#[path = "language/gb4e.rs"]
pub mod gb4e;
#[path = "reference/indexing.rs"]
pub mod indexing;
#[path = "foundation/keys.rs"]
pub mod keys;
#[path = "layout/links_color_columns.rs"]
pub mod links_color_columns;
#[path = "literal/listing_wrappers.rs"]
pub mod listing_wrappers;
#[path = "literal/lua.rs"]
pub mod lua;
#[path = "scientific/math.rs"]
pub mod math;
#[path = "language/multilingual.rs"]
pub mod multilingual;
#[path = "layout/page_styles.rs"]
pub mod page_styles;
#[path = "graphics/placed_object_layout.rs"]
pub mod placed_object_layout;
#[path = "reference/references.rs"]
pub mod references;
#[path = "scientific/scheme_statement_layout.rs"]
pub mod scheme_statement_layout;
#[path = "scientific/scientific.rs"]
pub mod scientific;
#[path = "alignment/table_rules.rs"]
pub mod table_rules;
#[path = "alignment/tables.rs"]
pub mod tables;
#[path = "graphics/tikz_diagrams.rs"]
pub mod tikz_diagrams;
#[path = "graphics/tikz_utilities.rs"]
pub mod tikz_utilities;
#[path = "layout/typography.rs"]
pub mod typography;
#[path = "graphics/visual_languages.rs"]
pub mod visual_languages;

use crate::config::CommandRule;
pub use context::{ContextIndex, InvocationContext};
use std::collections::BTreeMap;

pub mod capability_dispatch;
pub use capability_dispatch::{
    command_branch_ranges, command_data_end, command_data_ranges_in_context, command_signature,
    command_signature_in_context, context_ambiguous, context_header_signature,
    context_invocation_ranges, context_math_signature, has_scoped_command_data, header_signature,
    is_package_item,
};

pub use capability_dispatch::{
    scoped_environment_for_command, scoped_header_signature, scoped_invocation_signature,
};

/// Package-specific literal prefixes share one precedence order with the
/// scanner.
pub fn column_spec_slot(name: &str) -> Option<usize> {
    tables::column_spec_slot(name)
        .or_else(|| environments::column_spec_slot(name))
        .or_else(|| visual_languages::column_spec_slot(name))
}

pub fn alignment_environments() -> impl Iterator<Item = &'static str> {
    tables::ALIGNMENT_ENVIRONMENTS
        .iter()
        .chain(environments::ALIGNMENT_ENVIRONMENTS)
        .chain(equation_floats::ALIGNMENT_ENVIRONMENTS)
        .chain(visual_languages::ALIGNMENT_ENVIRONMENTS)
        .chain(circuits_timing::ALIGNMENT_ENVIRONMENTS)
        .chain(tikz_diagrams::ALIGNMENT_ENVIRONMENTS)
        .chain(math::ALIGNMENT_ENVIRONMENTS)
        .chain(scientific::ALIGNMENT_ENVIRONMENTS)
        .copied()
}

pub fn is_alignment_environment(name: &str) -> bool {
    tables::is_table(name)
        || environments::ALIGNMENT_ENVIRONMENTS.contains(&name)
        || equation_floats::ALIGNMENT_ENVIRONMENTS.contains(&name)
        || visual_languages::ALIGNMENT_ENVIRONMENTS.contains(&name)
        || circuits_timing::ALIGNMENT_ENVIRONMENTS.contains(&name)
        || tikz_diagrams::ALIGNMENT_ENVIRONMENTS.contains(&name)
        || math::ALIGNMENT_ENVIRONMENTS.contains(&name)
        || scientific::ALIGNMENT_ENVIRONMENTS.contains(&name)
}

pub fn default_list_environments() -> impl Iterator<Item = &'static str> {
    environments::ADDITIONAL_LIST_ENVIRONMENTS.iter().copied()
}

pub fn implicit_list_environments() -> impl Iterator<Item = &'static str> {
    classes::LIST_ENVIRONMENTS
        .iter()
        .chain(documents::LIST_ENVIRONMENTS)
        .chain(equation_floats::LIST_ENVIRONMENTS)
        .chain(typography::LIST_ENVIRONMENTS)
        .chain(references::LIST_ENVIRONMENTS)
        .copied()
}

pub fn verbatim_environments() -> impl Iterator<Item = &'static str> {
    environments::ADDITIONAL_VERBATIM_ENVIRONMENTS
        .iter()
        .chain(documents::VERBATIM_ENVIRONMENTS)
        .chain(circuits_timing::VERBATIM_ENVIRONMENTS)
        .chain(lua::VERBATIM_ENVIRONMENTS)
        .chain(code_algorithms::VERBATIM_ENVIRONMENTS)
        .chain(code_environments::VERBATIM_ENVIRONMENTS)
        .chain(code::VERBATIM_ENVIRONMENTS)
        .chain(listing_wrappers::VERBATIM_ENVIRONMENTS)
        .chain(references::VERBATIM_ENVIRONMENTS)
        .copied()
}

/// Extend one registry directly; providers avoid allocating intermediate maps.
fn extend_commands(commands: &mut BTreeMap<String, CommandRule>, specs: &[(&str, usize, bool)]) {
    commands.extend(specs.iter().map(|&(name, arguments, optional_arguments)| {
        (
            name.into(),
            CommandRule {
                arguments: Some(arguments),
                optional_arguments,
                ..Default::default()
            },
        )
    }));
}

fn add_extra_commands(commands: &mut BTreeMap<String, CommandRule>) {
    capability_dispatch::add_commands(commands);
}

#[path = "document/description.rs"]
pub mod description;

#[path = "document/easylist.rs"]
pub mod easylist;

#[path = "graphics/foreach.rs"]
pub mod foreach;

#[path = "graphics/tikz/mod.rs"]
pub mod tikz;

#[path = "graphics/tikz_scan.rs"]
pub mod tikz_scan;

#[path = "graphics/pgfplots_options.rs"]
pub mod pgfplots_options;
#[path = "graphics/pgfplots_table.rs"]
pub mod pgfplots_table;

#[path = "graphics/tree_layout.rs"]
pub mod tree_layout;

#[path = "literal/docstrip.rs"]
pub mod docstrip;

#[path = "reference/ist.rs"]
pub mod ist;

#[path = "reference/bst.rs"]
pub mod bst;
