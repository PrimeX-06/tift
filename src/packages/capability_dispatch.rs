//! Built-in providers and statically ordered capability dispatch.
use super::{
    InvocationContext, authoring, circuits_timing, cjk, classes, code, code_environments, commands,
    documents, environments, equation_floats, indexing, keys, links_color_columns,
    listing_wrappers, lua, math, multilingual, page_styles, references, scientific, tables,
    tikz_diagrams, tikz_utilities, typography, visual_languages,
};
use crate::config::CommandRule;
use std::collections::BTreeMap;
use std::ops::Range;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Category {
    Foundation,
    Documents,
    Languages,
    Layout,
    References,
    Alignment,
    Graphics,
    Literal,
    Scientific,
}

fn math_command(_: &str, name: &str, _: usize) -> Option<&'static str> {
    math::command(name).map(|signature| signature.shape)
}
fn document_command(_: &str, name: &str, _: usize) -> Option<&'static str> {
    documents::command_signature(name.trim_end_matches('*'))
}
fn key_command(_: &str, name: &str, _: usize) -> Option<&'static str> {
    keys::command_signature(name)
}
fn circuit_command(_: &str, name: &str, _: usize) -> Option<&'static str> {
    circuits_timing::command_signature(name.trim_end_matches('*'))
}
fn document_data(source: &str, name: &str, cursor: usize) -> Option<Vec<Range<usize>>> {
    authoring::command_signature(source, name, cursor)?;
    Some(
        authoring::command_header_end(source, name, cursor)
            .map(|end| std::iter::once(cursor..end).collect())
            .unwrap_or_default(),
    )
}

// Each provider declares its capabilities once. The macros below expand
// them into direct calls in capability priority order. Keeping dispatch static
// lets the optimizer inline the short name tests on the per-token hot path.
// Equal priorities follow declaration order.
macro_rules! providers {
    ($consumer:ident, $($parameters:tt)*) => {
        $consumer! {
            ($($parameters)*);
            Foundation {
                commands: (2, commands::command_signature),
                data_ends: (0, commands::command_header_end),
                metadata: (0, commands::is_metadata_command),
                data: (0, commands::command_data_ranges),
            }
            Foundation {
                commands: (3, key_command),
                data_ends: (1, keys::command_header_end),
                metadata: (1, keys::is_metadata_command),
                adders: (12, keys::add_command_rules),
            }
            Foundation {
                headers: (8, environments::header_signature),
            }
            Documents {
                headers: (2, classes::header_signature),
            }
            Documents {
                headers: (3, documents::header_signature),
                commands: (1, document_command),
                data: (0, documents::filename_ranges),
                metadata: (0, documents::is_file_reader),
                context_command: (1, documents::context_command_signature),
                context_data: (1, documents::context_command_data_ranges),
            }
            Documents {
                metadata: (0, documents::is_csv_command),
            }
            Documents {
                scoped_environment: (3, authoring_environment),
                scoped_headers: (4, authoring::header_signature),
                headers: (17, authoring::header_signature),
                commands: (13, authoring::command_signature),
                data_ends: (9, authoring::command_header_end),
                metadata: (9, authoring::is_metadata_command),
                adders: (15, authoring::add_command_rules),
                data: (1, document_data),
            }
            Languages {
                scoped_environment: (0, multilingual::environment_for_command),
                scoped_headers: (3, multilingual::header_signature),
                headers: (17, multilingual::header_signature),
                commands: (13, multilingual::command_signature),
                data_ends: (9, multilingual::command_header_end),
                metadata: (9, multilingual::is_metadata_command),
                adders: (15, multilingual::add_command_rules),
                data: (1, multilingual::command_data_ranges),
                branches: (1, multilingual::command_branch_ranges),
            }
            Languages {
                scoped_environment: (4, cjk::environment_for_command),
                scoped_headers: (2, cjk::header_signature),
                headers: (14, cjk::header_signature),
                commands: (8, cjk::command_signature),
                data_ends: (5, cjk::command_header_end),
                metadata: (5, cjk::is_metadata_command),
                adders: (10, cjk::add_command_rules),
            }
            Layout {
                headers: (4, equation_floats::header_signature),
                commands: (2, equation_floats::command_signature),
                adders: (0, equation_floats::add_command_rules),
            }
            Layout {
                headers: (11, links_color_columns::header_signature),
                commands: (5, links_color_columns::command_signature),
                adders: (7, links_color_columns::add_command_rules),
                data: (4, links_color_columns::command_data_ranges),
                context_invocation: (1, links_color_columns::context_invocation_ranges),
                context_command: (5, links_color_columns::context_command_signature),
            }
            Layout {
                headers: (12, page_styles::header_signature),
                commands: (6, page_styles::command_signature),
                data_ends: (3, page_styles::command_header_end),
                metadata: (3, page_styles::is_metadata_command),
                adders: (8, page_styles::add_command_rules),
            }
            Layout {
                scoped_environment: (5, typography::environment_for_command),
                scoped_headers: (1, typography::header_signature),
                headers: (13, typography::header_signature),
                commands: (7, typography::command_signature),
                data_ends: (4, typography::command_header_end),
                metadata: (4, typography::is_metadata_command),
                adders: (9, typography::add_command_rules),
            }
            References {
                scoped_environment: (1, references::environment_for_command),
                scoped_headers: (5, references::header_signature),
                headers: (16, references::header_signature),
                commands: (12, references::command_signature),
                data_ends: (8, references::command_header_end),
                metadata: (8, references::is_metadata_command),
                adders: (14, references::add_command_rules),
                data: (0, references::command_data_ranges),
                context_command: (1, references::context_command_signature),
                context_data: (1, references::context_command_data_ranges),
                context_ambiguous: (1, references::context_ambiguous),
                items: (0, references::is_package_item),
                branches: (1, references::command_branch_ranges),
            }
            References {
                commands: (9, indexing::command_signature),
                data_ends: (6, indexing::command_header_end),
                metadata: (6, indexing::is_metadata_command),
                adders: (11, indexing::add_command_rules),
            }
            Alignment {
                headers: (1, tables::header_signature),
                context_command: (1, tables::context_command_signature),
                context_data: (1, tables::context_command_data_ranges),
            }
            Graphics {
                scoped_environment: (6, visual_languages::environment_for_command),
                headers: (9, visual_languages::header_signature),
                commands: (4, visual_languages::command_signature),
                data_ends: (2, visual_languages::command_header_end),
                metadata: (2, visual_languages::is_metadata_command),
                context_data: (3, visual_languages::context_command_data_ranges),
                context_invocation: (2, visual_languages::psfrag_ranges),
                adders: (4, visual_languages::add_command_rules),
            }
            Graphics {
                headers: (10, circuits_timing::header_signature),
                commands: (11, circuit_command),
                adders: (5, circuits_timing::add_command_rules),
            }
            Graphics {
                scoped_environment: (7, tikz_environment),
                scoped_headers: (0, tikz_diagrams::header_signature),
                headers: (15, tikz_diagrams::header_signature),
                adders: (13, tikz_diagrams::add_command_rules),
            }
            Graphics {
                commands: (10, tikz_utilities::command_signature),
                data_ends: (7, tikz_utilities::command_header_end),
                metadata: (7, tikz_utilities::is_metadata_command),
                adders: (6, tikz_utilities::add_command_rules),
            }
            Literal {
                headers: (6, code::header_signature),
                adders: (2, code::add_command_rules),
                context_data: (2, code::context_command_data_ranges),
            }
            Literal {
                headers: (7, code_environments::header_signature),
                adders: (3, code_environments::add_command_rules),
            }
            Literal {
                headers: (5, lua::header_signature),
                adders: (1, lua::add_command_rules),
            }
            Literal {
                headers: (19, listing_wrappers::header_signature),
                context_header: (1, listing_wrappers::context_header_signature),
            }
            Scientific {
                headers: (0, math::header_signature),
                commands: (0, math_command),
            }
            Scientific {
                scoped_environment: (2, scientific::environment_for_command),
                scoped_headers: (6, scientific::header_signature),
                data_ends: (10, scientific::command_header_end),
                metadata: (10, scientific::is_metadata_command),
                adders: (16, scientific::add_command_rules),
                data: (2, scientific::command_data_ranges),
                context_command: (0, scientific::context_command_signature),
                context_data: (0, scientific::context_command_data_ranges),
                context_ambiguous: (0, scientific::context_ambiguous),
                context_math: (0, scientific::context_math_signature),
                context_invocation: (0, scientific::context_invocation_ranges),
                context_header: (0, scientific::context_header_signature),
            }
        }
    };
}

macro_rules! validate_field {
    (scoped_headers) => {
        1u16 << 14
    };
    (scoped_environment) => {
        1u16 << 15
    };
    (commands) => {
        1u16 << 0
    };
    (data_ends) => {
        1u16 << 1
    };
    (metadata) => {
        1u16 << 2
    };
    (adders) => {
        1u16 << 3
    };
    (headers) => {
        1u16 << 4
    };
    (data) => {
        1u16 << 5
    };
    (branches) => {
        1u16 << 6
    };
    (context_invocation) => {
        1u16 << 7
    };
    (context_command) => {
        1u16 << 8
    };
    (context_data) => {
        1u16 << 9
    };
    (context_ambiguous) => {
        1u16 << 10
    };
    (items) => {
        1u16 << 11
    };
    (context_math) => {
        1u16 << 12
    };
    (context_header) => {
        1u16 << 13
    };
}
macro_rules! validate_providers {
    ((); $($category:ident { $($field:ident: ($priority:literal, $callback:path),)* })*) => {
        $(
            const _: () = {
                let _ = Category::$category;
                let mut used = 0u16;
                $(
                    let capability = validate_field!($field);
                    assert!(used & capability == 0, "duplicate provider capability");
                    used |= capability;
                    assert!($priority < 32, "capability priority must be below 32");
                )*
                let _ = used;
            };
        )*
    };
}
providers!(validate_providers,);

macro_rules! invoke {
    (first, $rank:literal, ($($argument:expr),*), ($priority:literal, $callback:path)) => {
        if $rank == $priority && let Some(value) = $callback($($argument),*) {
            return Some(value);
        }
    };
    (any, $rank:literal, ($($argument:expr),*), ($priority:literal, $callback:path)) => {
        if $rank == $priority && $callback($($argument),*) {
            return true;
        }
    };
    (each, $rank:literal, ($($argument:expr),*), ($priority:literal, $callback:path)) => {
        if $rank == $priority {
            $callback($($argument),*);
        }
    };
}

macro_rules! select_capability {
    (scoped_headers, $mode:ident, $arguments:tt, $rank:literal;
        scoped_headers: $value:tt, $($rest:tt)*) => {
        invoke!($mode, $rank, $arguments, $value);
    };
    (scoped_environment, $mode:ident, $arguments:tt, $rank:literal;
        scoped_environment: $value:tt, $($rest:tt)*) => {
        invoke!($mode, $rank, $arguments, $value);
    };
    (commands, $mode:ident, $arguments:tt, $rank:literal;
        commands: $value:tt, $($rest:tt)*) => {
        invoke!($mode, $rank, $arguments, $value);
    };
    (data_ends, $mode:ident, $arguments:tt, $rank:literal;
        data_ends: $value:tt, $($rest:tt)*) => {
        invoke!($mode, $rank, $arguments, $value);
    };
    (metadata, $mode:ident, $arguments:tt, $rank:literal;
        metadata: $value:tt, $($rest:tt)*) => {
        invoke!($mode, $rank, $arguments, $value);
    };
    (adders, $mode:ident, $arguments:tt, $rank:literal;
        adders: $value:tt, $($rest:tt)*) => {
        invoke!($mode, $rank, $arguments, $value);
    };
    (headers, $mode:ident, $arguments:tt, $rank:literal;
        headers: $value:tt, $($rest:tt)*) => {
        invoke!($mode, $rank, $arguments, $value);
    };
    (data, $mode:ident, $arguments:tt, $rank:literal;
        data: $value:tt, $($rest:tt)*) => {
        invoke!($mode, $rank, $arguments, $value);
    };
    (branches, $mode:ident, $arguments:tt, $rank:literal;
        branches: $value:tt, $($rest:tt)*) => {
        invoke!($mode, $rank, $arguments, $value);
    };
    (context_invocation, $mode:ident, $arguments:tt, $rank:literal;
        context_invocation: $value:tt, $($rest:tt)*) => {
        invoke!($mode, $rank, $arguments, $value);
    };
    (context_command, $mode:ident, $arguments:tt, $rank:literal;
        context_command: $value:tt, $($rest:tt)*) => {
        invoke!($mode, $rank, $arguments, $value);
    };
    (context_data, $mode:ident, $arguments:tt, $rank:literal;
        context_data: $value:tt, $($rest:tt)*) => {
        invoke!($mode, $rank, $arguments, $value);
    };
    (context_ambiguous, $mode:ident, $arguments:tt, $rank:literal;
        context_ambiguous: $value:tt, $($rest:tt)*) => {
        invoke!($mode, $rank, $arguments, $value);
    };
    (items, $mode:ident, $arguments:tt, $rank:literal;
        items: $value:tt, $($rest:tt)*) => {
        invoke!($mode, $rank, $arguments, $value);
    };
    (context_math, $mode:ident, $arguments:tt, $rank:literal;
        context_math: $value:tt, $($rest:tt)*) => {
        invoke!($mode, $rank, $arguments, $value);
    };
    (context_header, $mode:ident, $arguments:tt, $rank:literal;
        context_header: $value:tt, $($rest:tt)*) => {
        invoke!($mode, $rank, $arguments, $value);
    };
    ($field:ident, $mode:ident, $arguments:tt, $rank:literal;
        $other:ident: $value:tt, $($rest:tt)*) => {
        select_capability!($field, $mode, $arguments, $rank; $($rest)*);
    };
    ($field:ident, $mode:ident, $arguments:tt, $rank:literal;) => {};
}

macro_rules! ordered_capabilities {
    ($field:ident, $mode:ident, $arguments:tt; $providers:tt;) => {};
    ($field:ident, $mode:ident, $arguments:tt;
        [$({$($capabilities:tt)*})*]; $rank:literal, $($rest:literal,)*) => {
        $(select_capability!($field, $mode, $arguments, $rank; $($capabilities)*);)*
        ordered_capabilities!($field, $mode, $arguments;
            [$({$($capabilities)*})*]; $($rest,)*);
    };
}
macro_rules! dispatch {
    (($field:ident, $mode:ident, $arguments:tt);
        $($category:ident {$($capabilities:tt)*})*) => {
        ordered_capabilities!($field, $mode, $arguments; [$({$($capabilities)*})*];
            0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15,
            16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31,);
    };
}

pub fn command_signature(source: &str, name: &str, cursor: usize) -> Option<&'static str> {
    providers!(dispatch, commands, first, (source, name, cursor));
    None
}
pub fn header_signature(name: &str) -> Option<&'static str> {
    providers!(dispatch, headers, first, (name));
    None
}
pub fn command_data_end(source: &str, name: &str, cursor: usize) -> Option<usize> {
    providers!(dispatch, data_ends, first, (source, name, cursor));
    None
}
pub fn has_scoped_command_data(name: &str) -> bool {
    providers!(dispatch, metadata, any, (name));
    tikz_diagrams::is_data_command(name)
        || matches!(name, "addplot" | "pgfplotstableread" | "texttiming")
}
pub fn add_commands(commands: &mut BTreeMap<String, CommandRule>) {
    providers!(dispatch, adders, each, (commands));
}
pub fn command_signature_in_context(
    source: &str,
    name: &str,
    cursor: usize,
    context: &InvocationContext<'_>,
) -> Option<&'static str> {
    providers!(
        dispatch,
        context_command,
        first,
        (source, name, cursor, context)
    );
    command_signature(source, name, cursor)
}
pub fn command_data_ranges_in_context(
    source: &str,
    name: &str,
    cursor: usize,
    context: &InvocationContext<'_>,
) -> Option<Vec<Range<usize>>> {
    providers!(
        dispatch,
        context_data,
        first,
        (source, name, cursor, context)
    );
    providers!(dispatch, data, first, (source, name, cursor));
    None
}
pub fn context_math_signature(
    name: &str,
    context: &InvocationContext<'_>,
) -> Option<math::Signature> {
    providers!(dispatch, context_math, first, (name, context));
    None
}
pub fn context_ambiguous(name: &str, context: &InvocationContext<'_>) -> Option<&'static str> {
    providers!(dispatch, context_ambiguous, first, (name, context));
    None
}
pub fn context_invocation_ranges(
    source: &str,
    name: &str,
    cursor: usize,
    context: &InvocationContext<'_>,
) -> Option<Result<Vec<crate::syntax::xparse::ArgumentSlot>, Range<usize>>> {
    providers!(
        dispatch,
        context_invocation,
        first,
        (source, name, cursor, context)
    );
    None
}
pub fn context_header_signature(
    name: &str,
    context: &InvocationContext<'_>,
) -> Option<&'static str> {
    providers!(dispatch, context_header, first, (name, context));
    None
}
pub fn is_package_item(name: &str, environment: &str) -> bool {
    providers!(dispatch, items, any, (name, environment));
    false
}
pub fn command_branch_ranges(source: &str, name: &str, cursor: usize) -> Option<Vec<Range<usize>>> {
    providers!(dispatch, branches, first, (source, name, cursor));
    None
}

pub fn scoped_header_signature(name: &str) -> Option<&'static str> {
    visual_languages::header_signature(name).or_else(|| shared_header_signature(name))
}

fn shared_header_signature(name: &str) -> Option<&'static str> {
    providers!(dispatch, scoped_headers, first, (name));
    None
}

pub fn scoped_invocation_signature(
    source: &str,
    cursor: usize,
    name: &str,
) -> Option<&'static str> {
    matches!(name, "function" | "variable" | "codedescribe")
        .then_some("om")
        .or_else(|| visual_languages::invocation_signature(source, cursor, name))
        .or_else(|| shared_header_signature(name))
}

pub fn scoped_environment_for_command(name: &str) -> Option<&str> {
    providers!(dispatch, scoped_environment, first, (name));
    None
}

fn header_environment(name: &str, header: fn(&str) -> Option<&'static str>) -> Option<&str> {
    [Some(name), name.strip_prefix("end")]
        .into_iter()
        .flatten()
        .find(|name| header(name).is_some())
}
fn authoring_environment(name: &str) -> Option<&str> {
    header_environment(name, authoring::header_signature)
}
fn tikz_environment(name: &str) -> Option<&str> {
    header_environment(name, tikz_diagrams::header_signature)
}
