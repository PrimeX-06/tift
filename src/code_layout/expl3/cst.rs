//! Argument recovery specific to the expl3 reader.

use crate::syntax;
pub(crate) use crate::tex_cst::{Cst, Kind};

impl Cst {
    // A protected span may merge multiple complete arguments. Recover their
    // outer boundaries only when the ordinary reader accounts for the span.
    pub(super) fn covered_arguments(&self, source: &str, start: usize, call: &super::Call) -> bool {
        let mut covered = false;
        for token in &self.tokens[self.index(start)..self.index(call.end)] {
            if token.kind != Kind::Verbatim {
                continue;
            }
            if token.range.start < start || token.range.end > call.end {
                return false;
            }
            let first = crate::trivia::skip_until(source, token.range.start, token.range.end);
            let whole = call.arguments.iter().any(|a| a.range.start == first)
                && call
                    .arguments
                    .iter()
                    .any(|a| a.range.end == token.range.end);
            // A protected key or pattern may also be strictly inside a
            // balanced group. Its content must stay opaque to the printer.
            let nested = call.arguments.iter().any(|a| {
                a.range.start < token.range.start
                    && token.range.end < a.range.end
                    && source[a.range.clone()].starts_with('{')
            });
            if !whole && !nested {
                return false;
            }
            covered = true;
        }
        covered
    }

    pub(super) fn argument_end(&self, text: &str, start: usize) -> Option<usize> {
        let index = self.index(start);
        let token = self.tokens.get(index)?;
        if token.range.end > text.len()
            || matches!(token.control(text), Some("ExplSyntaxOn" | "ExplSyntaxOff"))
        {
            return None;
        }
        let end = match token.kind {
            Kind::Open => self.tokens[self.after_group(index)? - 1].range.end,
            Kind::Verbatim
                if text[start..].starts_with('{')
                    && syntax::balanced_end(text, start, b'{', b'}') == Some(token.range.end) =>
            {
                token.range.end
            }
            Kind::Close | Kind::Error | Kind::Verbatim => return None,
            Kind::Parameter => super::tex_argument_end(text, start)?,
            _ => token.range.end,
        };
        (end <= text.len()).then_some(end)
    }
}
