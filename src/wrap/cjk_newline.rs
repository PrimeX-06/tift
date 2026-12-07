//! In ordinary xeCJK text, default CJK spacing discards an intervening space.
//! Only recognize a literal, self-contained preamble. A class name in a comment,
//! a fragment, a macro argument or a conditional cannot establish this property.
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
            // A following command can change the space policy, read raw tokens
            // or enter another environment. End the proven region at that point.
            let end = source[offset..]
                .find(['\\', '{', '}', '$', '#', '^', '&', '~', '_'])
                .unwrap_or(source.len() - offset);
            return offset..offset + end;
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

pub(super) fn tight(left: &str, right: &str) -> bool {
    const fn ordinary(c: char) -> bool {
        matches!(c, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{3041}'..='\u{3096}' | '\u{30a1}'..='\u{30fa}' | 'ー' | '。' | '、' | '，' | '．' | '；' | '：' | '！' | '？' | '「' | '」' | '『' | '』' | '（' | '）')
    }
    left.chars().next_back().is_some_and(ordinary) && right.chars().next().is_some_and(ordinary)
}
