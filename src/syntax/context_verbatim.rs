//! `ConTeXt` verbatim input uses literal delimiters and line-oriented buffers.
use crate::syntax;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum DocumentProbe {
    #[default]
    Leading,
    Comment,
    Command(usize),
    Environment,
    Settled(bool),
}

impl DocumentProbe {
    pub(super) fn append(&mut self, source: &str, start: usize) -> bool {
        let mut cursor = start;
        let command = match *self {
            Self::Settled(found) => return found,
            Self::Environment => {
                let tail = &source[source.floor_char_boundary(start.saturating_sub(14))..];
                if Self::marker(tail) {
                    *self = Self::Settled(true);
                    return true;
                }
                return false;
            }
            Self::Command(at) => at,
            Self::Leading | Self::Comment => {
                if matches!(*self, Self::Comment) {
                    cursor = syntax::line_end(source, start);
                    if cursor == source.len() && !source.ends_with('\n') {
                        return false;
                    }
                    *self = Self::Leading;
                }
                loop {
                    cursor = syntax::skip_space(source, cursor);
                    if cursor == source.len() {
                        return false;
                    }
                    if source.as_bytes()[cursor] != b'%' {
                        break;
                    }
                    cursor = syntax::line_end(source, cursor);
                    if cursor == source.len() && !source.ends_with('\n') {
                        *self = Self::Comment;
                        return false;
                    }
                }
                cursor
            }
        };
        let Some((name, end)) = syntax::command_at(source, command) else {
            *self = if source.as_bytes()[command] == b'\\' {
                Self::Command(command)
            } else {
                Self::Settled(false)
            };
            return false;
        };
        let found = matches!(
            name,
            "startcomponent"
                | "startdocument"
                | "starttext"
                | "startproject"
                | "startproduct"
                | "startenvironment"
                | "usemodule"
                | "useMPlibrary"
                | "setupbodyfont"
        ) || name == "environment" && Self::marker(source);
        *self = if end == source.len() && name.len() <= "startenvironment".len() {
            Self::Command(command)
        } else if name == "environment" && !found {
            Self::Environment
        } else {
            Self::Settled(found)
        };
        found
    }

    fn marker(source: &str) -> bool {
        source.contains(r"\startcomponent") || source.contains(r"\startdocument")
    }
}

pub(super) fn document(source: &str) -> bool {
    DocumentProbe::default().append(source, 0)
}

pub(super) const MP_GRAPHIC: &str = "startuseMPgraphic";

pub(super) fn reader_end(source: &str, name: &str, end: usize) -> Option<usize> {
    if name == "discretionary" {
        let class = source[syntax::skip_trivia(source, end)..].strip_prefix("class")?;
        let number = class.trim_start();
        let digits = number.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        let mut end = source.len() - number.len() + digits;
        for _ in 0..3 {
            end = syntax::balanced_end(source, syntax::skip_trivia(source, end), b'{', b'}')?;
        }
        return Some(end);
    }
    literal_reader_end(source, name, end)
}

pub(super) fn literal_reader_end(source: &str, name: &str, end: usize) -> Option<usize> {
    match name {
        "type" | "typ" => {
            let mut start = syntax::skip_trivia(source, end);
            if source[start..].starts_with('[') {
                start =
                    syntax::skip_trivia(source, syntax::balanced_end(source, start, b'[', b']')?);
            }
            let delimiter = source[start..].chars().next()?;
            let body = start + delimiter.len_utf8();
            let close = match delimiter {
                '{' => return crate::packages::code::raw_group_end(source, start),
                '<' if source[body..].starts_with('<') => '>',
                '<' => return None,
                c if c.is_alphanumeric() || c.is_whitespace() => return None,
                c => return source[body..].find(c).map(|at| body + at + c.len_utf8()),
            };
            let mut depth = 1;
            for (at, ch) in source[body..].char_indices() {
                if ch == delimiter {
                    depth += 1;
                } else if ch == close {
                    depth -= 1;
                    if depth == 0 {
                        return Some(body + at + 1);
                    }
                }
            }
            None
        }
        "startbuffer" | "starttyping" | "startluacode" | "startMPcode" | "startMPdefinitions"
        | "startMPinclusions" | MP_GRAPHIC => {
            let suffix = &name["start".len()..];
            let mut depth = 1;
            for (offset, _) in source[end..].match_indices('\\') {
                let at = end + offset;
                let Some((marker, finish)) = syntax::command_at(source, at) else {
                    continue;
                };
                if marker == name {
                    depth += 1;
                } else if marker.strip_prefix("stop") == Some(suffix) {
                    depth -= 1;
                    if depth == 0 {
                        return Some(finish);
                    }
                }
            }
            None
        }
        _ => None,
    }
}
