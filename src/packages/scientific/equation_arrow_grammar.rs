//! `WithArrows` alignments and its repeated leading option arguments.

use super::{ArgumentSlot, CommandSpec, InvocationContext, Range};

pub(super) const ALIGNMENT_ENVIRONMENTS: &[&str] =
    &["WithArrows", "DispWithArrows", "DispWithArrows*"];

specifications! {
    "WithArrowsOptions" => ("m", "U", "m"),
    "WithArrowsNewStyle" => ("mm", "UU", "mm"),
}

pub(super) fn header_signature(name: &str) -> Option<&'static str> {
    Some(match name {
        "WithArrows" => "!o",
        // The starred wrapper delegates its remaining arguments directly.
        "DispWithArrows" | "DispWithArrows*" => "!d<> !o",
        _ => return None,
    })
}

pub(super) fn environment_for_command(name: &str) -> Option<&str> {
    if header_signature(name).is_some() {
        Some(name)
    } else {
        name.strip_prefix("end")
            .filter(|name| header_signature(name).is_some())
    }
}

pub(super) fn is_context_metadata(name: &str) -> bool {
    name.trim_end_matches('*') == "Arrow"
}

pub(super) fn context_specification(
    name: &str,
    context: &InvocationContext<'_>,
) -> Option<CommandSpec> {
    (name.trim_end_matches('*') == "Arrow"
        && ALIGNMENT_ENVIRONMENTS.contains(&context.environment()?))
    .then_some(CommandSpec::new("o d<> m !o", "UUTU", "o d<>"))
}

pub(super) fn command_data_ranges(
    source: &str,
    name: &str,
    cursor: usize,
    context: &InvocationContext<'_>,
) -> Option<Vec<Range<usize>>> {
    let specification = context_specification(name, context)?;
    let mut ranges = Vec::new();
    Some(
        match scan_invocation(source, name, cursor, context, |argument| {
            if specification.domains.as_bytes().get(argument.slot) == Some(&b'U') {
                ranges.push(argument.range);
            }
        })? {
            Ok(()) => ranges,
            Err(range) => {
                ranges.clear();
                ranges.push(range);
                ranges
            }
        },
    )
}

/// Logical indices account for absent optional arguments in every consumer.
pub(super) fn invocation_ranges(
    source: &str,
    name: &str,
    cursor: usize,
    context: &InvocationContext<'_>,
) -> Option<Result<Vec<ArgumentSlot>, Range<usize>>> {
    let mut ranges = Vec::new();
    Some(
        scan_invocation(source, name, cursor, context, |argument| {
            ranges.push(argument);
        })?
        .map(|()| ranges),
    )
}

fn scan_invocation(
    source: &str,
    name: &str,
    cursor: usize,
    context: &InvocationContext<'_>,
    mut visit: impl FnMut(ArgumentSlot),
) -> Option<Result<(), Range<usize>>> {
    if name != "Arrow" || !ALIGNMENT_ENVIRONMENTS.contains(&context.environment()?) {
        return None;
    }
    Some((|| {
        let option = crate::syntax::xparse::Signature::parse("o").expect("valid package grammar");
        let mut next = crate::trivia::skip(source, cursor);
        while source.as_bytes().get(next) == Some(&b'[') {
            next = option
                .scan(source, next..source.len(), |argument, _| visit(argument))
                .ok_or(next..source.len())?;
        }
        for (index, shape) in [(1, "d<>"), (2, "m"), (3, "!o")] {
            let signature =
                crate::syntax::xparse::Signature::parse(shape).expect("valid package grammar");
            let start = if shape.starts_with('!') {
                next
            } else {
                crate::trivia::skip(source, next)
            };
            next = signature
                .scan(source, next..source.len(), |mut argument, _| {
                    argument.slot = index;
                    visit(argument);
                })
                .ok_or(start..source.len())?;
        }
        Ok(())
    })())
}
