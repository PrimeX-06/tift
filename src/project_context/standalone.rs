use super::{Input, syntax, trivia_end};

fn image_mode(options: &str) -> Option<bool> {
    let mut depth = 0usize;
    let mut mode = None;
    for item in options.split(|ch| match ch {
        '{' => {
            depth += 1;
            false
        }
        '}' => {
            depth = depth.saturating_sub(1);
            false
        }
        ',' => depth == 0,
        _ => false,
    }) {
        if let Some((key, value)) = item.split_once('=')
            && key.trim() == "mode"
        {
            mode = Some(
                value
                    .trim()
                    .trim_start_matches('{')
                    .trim_end_matches('}')
                    .trim()
                    != "tex",
            );
        }
    }
    mode
}

pub(super) fn call_mode(source: &str, input: &Input) -> Option<bool> {
    let (_, end) = syntax::command_at(source, input.span.start)?;
    let start = trivia_end(source, end);
    let end = syntax::balanced_end(source, start, b'[', b']')?;
    image_mode(&source[start + 1..end - 1])
}

pub(super) fn setting(source: &str, input: &Input, command: &str, names: &str) -> Option<bool> {
    match command {
        "usepackage" | "RequirePackage"
            if names.split(',').any(|name| name == "standalone.sty") =>
        {
            call_mode(source, input)
        }
        "standaloneconfig" => {
            let start = trivia_end(source, input.span.start + 1 + command.len());
            image_mode(&source[start + 1..input.span.end - 1])
        }
        _ => None,
    }
}
