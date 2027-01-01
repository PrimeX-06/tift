use crate::packages::context::InvocationContext;
use crate::{syntax, trivia};

fn option_end(source: &str, start: usize) -> Option<usize> {
    delimited_end(source, start, b']')
}

// TeX delimited parameters stop at the first closing delimiter outside brace
// groups. Parentheses within a braced expression and delimiters in comments or
// control symbols belong to the argument and must not end the statement.
fn delimited_end(source: &str, start: usize, close: u8) -> Option<usize> {
    let mut cursor = start + 1;
    while let Some(&byte) = source.as_bytes().get(cursor) {
        match byte {
            byte if byte == close => return Some(cursor + 1),
            b'}' => return None,
            b'{' => cursor = syntax::balanced_end(source, cursor, b'{', b'}')?,
            b'\\' => cursor = syntax::command_at(source, cursor)?.1,
            b'%' => cursor += source[cursor..].find('\n')? + 1,
            _ => cursor += 1,
        }
    }
    None
}

fn decimal_tail(input: &str) -> Option<&str> {
    let unsigned = input.strip_prefix(['+', '-']).unwrap_or(input);
    let digits = |ch: char| ch.is_ascii_digit();
    let tail = unsigned.trim_start_matches(digits);
    let fraction = tail.strip_prefix('.').unwrap_or(tail);
    let rest = fraction.trim_start_matches(digits);
    (tail.len() < unsigned.len() || rest.len() < fraction.len()).then_some(rest)
}

fn coordinate_end(source: &str, start: usize) -> Option<usize> {
    let mut tail = source.get(start..)?.strip_prefix('(')?;
    for delimiter in [',', ')'] {
        tail = decimal_tail(tail.trim_start_matches([' ', '\t']))?
            .trim_start_matches([' ', '\t'])
            .strip_prefix(delimiter)?;
    }
    Some(source.len() - tail.len())
}

pub fn put_body(source: &str, end: usize) -> Option<std::ops::Range<usize>> {
    let after_coordinates = object_end(source, end, "c")?;
    let start = trivia::header_trivia_end(source, after_coordinates, source.len())?;
    Some(start..syntax::balanced_end(source, start, b'{', b'}')?)
}

pub fn sibling_end(
    source: &str,
    _at: usize,
    end: usize,
    env: &str,
    name: &str,
    context: &InvocationContext<'_>,
) -> Option<usize> {
    if matches!(env, "tikzpicture" | "scope")
        && context.has_package("tkz-euclide")
        && let Some(signature) = super::tikz_utilities::tkz_euclide_signature(name)
    {
        return object_end(source, end, signature);
    }
    if env == "picture" {
        return object_end(
            source,
            end,
            match name {
                "put" => "pm",
                "multiput" => "ppnm",
                _ => return None,
            },
        );
    }
    let (package, signature) = match (env, name) {
        ("floatrow" | "subfloatrow" | "subfloatrow*", "floatbox") => ("floatrow", "omooomm"),
        ("floatrow" | "subfloatrow" | "subfloatrow*", "ffigbox" | "ttabbox" | "fcapside") => {
            ("floatrow", "ooomm")
        }
        (
            "ganttchart",
            "gantttitle"
            | "gantttitlelist"
            | "ganttmilestone"
            | "ganttlinkedmilestone"
            | "ganttlink",
        ) => ("pgfgantt", "omm"),
        ("ganttchart", "ganttbar" | "ganttlinkedbar" | "ganttgroup" | "ganttlinkedgroup") => {
            ("pgfgantt", "ommm")
        }
        ("msc", "declinst") => ("msc", "sommm"),
        ("msc", "declinst*") => ("msc", "ommm"),
        // schedule.sty:382-398 defines the built-in four-argument appointment.
        ("schedule", "class") => ("schedule", "mmmm"),
        ("dependency", "deproot") => ("tikz-dependency", "omm"),
        ("dependency", "depedge") => ("tikz-dependency", "ommm"),
        ("dependency", "wordgroup" | "groupedge") => ("tikz-dependency", "ommmm"),
        ("overpic" | "Overpic", "put") => ("overpic", "pm"),
        ("overpic" | "Overpic", "multiput") => ("overpic", "ppnm"),
        _ => return None,
    };
    if !context.has_package(package) {
        return None;
    }
    let finish = object_end(source, end, signature)?;
    if env == "schedule" && source[end..finish].contains(['\\', '%', '#']) {
        return None;
    }
    Some(finish)
}

fn object_end(source: &str, end: usize, signature: &str) -> Option<usize> {
    signature.bytes().try_fold(end, |cursor, slot| {
        let start = trivia::header_trivia_end(source, cursor, source.len())?;
        match slot {
            b's' if source.as_bytes().get(start) == Some(&b'*') => Some(start + 1),
            b'o' if source.as_bytes().get(start) == Some(&b'[') => option_end(source, start),
            b's' | b'o' => Some(cursor),
            b'c' if source.as_bytes().get(start) == Some(&b'(') => {
                delimited_end(source, start, b')')
            }
            b'p' => coordinate_end(source, start),
            b'm' => syntax::balanced_end(source, start, b'{', b'}'),
            b'n' => {
                let end = syntax::balanced_end(source, start, b'{', b'}')?;
                let count = source[start + 1..end - 1].trim_matches([' ', '\t']);
                (!count.is_empty() && count.bytes().all(|byte| byte.is_ascii_digit()))
                    .then_some(end)
            }
            _ => None,
        }
    })
}
