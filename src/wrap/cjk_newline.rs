//! In ordinary xeCJK text, default CJK spacing discards an intervening space.
//! Only recognize a literal, self-contained preamble and known body commands.
//! Unknown commands may change space handling or read tokens without expansion.
use std::ops::Range;

pub(super) fn ordinary_text(source: &str) -> Range<usize> {
    if !source.contains("ctex") && !source.contains("xeCJK") {
        return 0..0;
    }
    let xelatex = source
        .lines()
        .take_while(|line| line.trim().is_empty() || line.trim_start().starts_with('%'))
        .any(|line| {
            line.trim()
                .strip_prefix('%')
                .and_then(|s| s.trim().split_once('='))
                .is_some_and(|(key, v)| {
                    key.trim().eq_ignore_ascii_case("!tex program")
                        && v.trim().eq_ignore_ascii_case("xelatex")
                })
        });
    let mut cjk = false;
    let mut class = false;
    let mut offset = 0;
    for line in source.split_inclusive('\n') {
        offset += line.len();
        let code = line.split('%').next().unwrap_or("").trim();
        if code.is_empty() {
            continue;
        }
        if code == "\\begin{document}" && class && cjk {
            return if safe_body(source, offset) {
                offset..source.len()
            } else {
                0..0
            };
        }
        if cjk
            && code
                .strip_prefix("\\setCJKmainfont{")
                .and_then(|v| v.strip_suffix('}'))
                .is_some_and(|name| {
                    !name.is_empty()
                        && name
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'-'))
                })
        {
            continue;
        }
        let package = code.starts_with("\\usepackage");
        let Some(rest) = code
            .strip_prefix("\\documentclass")
            .or_else(|| code.strip_prefix("\\usepackage"))
        else {
            return 0..0;
        };
        let mut rest = rest.trim_start();
        if let Some(options) = rest.strip_prefix('[') {
            let Some((list, tail)) = options.split_once(']') else {
                return 0..0;
            };
            if !list.split(',').all(|s| {
                matches!(
                    s.trim(),
                    "UTF8"
                        | "UTF-8"
                        | "fontset=fandol"
                        | "fontset=windows"
                        | "a4paper"
                        | "10pt"
                        | "11pt"
                        | "12pt"
                        | "nospace"
                )
            }) {
                return 0..0;
            }
            rest = tail.trim_start();
        }
        let Some(name) = rest.strip_prefix('{').and_then(|s| s.strip_suffix('}')) else {
            return 0..0;
        };
        if package && class && name == "xeCJK" {
            cjk = true;
        } else if !package
            && !class
            && matches!(
                name,
                "article" | "book" | "report" | "ctexart" | "ctexbook" | "ctexrep"
            )
        {
            class = true;
            cjk = xelatex && name.starts_with("ctex");
        } else {
            return 0..0;
        }
    }
    0..0
}

fn safe_body(source: &str, mut cursor: usize) -> bool {
    while cursor < source.len() {
        match source.as_bytes()[cursor] {
            b'%' => {
                cursor = source[cursor..]
                    .find('\n')
                    .map_or(source.len(), |end| cursor + end + 1);
            }
            b'\\' => {
                let Some((name, end)) = crate::syntax::command_at(source, cursor) else {
                    return false;
                };
                if matches!(name, "begin" | "end") {
                    let start = crate::trivia::skip(source, end);
                    let Some(group_end) = crate::syntax::balanced_end(source, start, b'{', b'}')
                    else {
                        return false;
                    };
                    let environment = &source[start + 1..group_end - 1];
                    if !matches!(
                        environment,
                        "document"
                            | "quote"
                            | "quotation"
                            | "verse"
                            | "itemize"
                            | "enumerate"
                            | "description"
                            | "center"
                            | "flushleft"
                            | "flushright"
                            | "minipage"
                    ) {
                        return false;
                    }
                    cursor = group_end;
                    continue;
                }
                if !matches!(
                    name,
                    "section"
                        | "section*"
                        | "subsection"
                        | "subsection*"
                        | "subsubsection"
                        | "subsubsection*"
                        | "chapter"
                        | "chapter*"
                        | "paragraph"
                        | "paragraph*"
                        | "textbf"
                        | "textit"
                        | "texttt"
                        | "emph"
                        | "underline"
                        | "textrm"
                        | "textsf"
                        | "textsc"
                        | "textmd"
                        | "textnormal"
                        | "textcolor"
                        | "foreignlanguage"
                        | "cite"
                        | "parencite"
                        | "textcite"
                        | "autocite"
                        | "ref"
                        | "pageref"
                        | "eqref"
                        | "label"
                        | "footnote"
                        | "footnotemark"
                        | "LaTeX"
                        | "TeX"
                        | "today"
                        | "and"
                        | "item"
                ) {
                    return false;
                }
                cursor = end;
            }
            _ => {
                cursor += source[cursor..]
                    .chars()
                    .next()
                    .expect("cursor precedes source end")
                    .len_utf8();
            }
        }
    }
    true
}

pub(super) fn tight(left: &str, right: &str) -> bool {
    fn edge(source: &str, from_left: bool) -> Option<char> {
        let source = source.trim();
        if source.is_empty() {
            return None;
        }
        let wrappers = [
            "textbf",
            "textit",
            "texttt",
            "emph",
            "underline",
            "textrm",
            "textsf",
            "textsc",
            "textmd",
            "textnormal",
        ];
        if from_left && source.ends_with('}') {
            let mut depth = 0usize;
            for (offset, ch) in source.char_indices().rev() {
                match ch {
                    '}' => depth += 1,
                    '{' => {
                        depth -= 1;
                        if depth == 0 {
                            let command_start = source[..offset].rfind('\\')?;
                            let (name, end) = crate::syntax::command_at(source, command_start)?;
                            if wrappers.contains(&name) && end == offset {
                                return edge(&source[offset + 1..source.len() - 1], true);
                            }
                            break;
                        }
                    }
                    _ => {}
                }
            }
        } else if !from_left && source.starts_with('\\') {
            let (name, end) = crate::syntax::command_at(source, 0)?;
            let start = crate::trivia::skip(source, end);
            if wrappers.contains(&name)
                && source.as_bytes().get(start) == Some(&b'{')
                && let Some(group_end) = crate::syntax::balanced_end(source, start, b'{', b'}')
            {
                return edge(&source[start + 1..group_end - 1], false);
            }
        }
        if from_left {
            source.chars().next_back()
        } else {
            source.chars().next()
        }
    }

    const fn ordinary(c: char) -> bool {
        matches!(c, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{3041}'..='\u{3096}' | '\u{30a1}'..='\u{30fa}' | 'ー' | '。' | '、' | '，' | '．' | '；' | '：' | '！' | '？' | '「' | '」' | '『' | '』' | '（' | '）')
    }
    edge(left, true).is_some_and(ordinary) && edge(right, false).is_some_and(ordinary)
}
