use crate::lexical_index::{SourceToken, SourceTokenKind};

pub(super) fn binding_slot(name: &str) -> usize {
    (usize::from(name.as_bytes()[0]) ^ name.len().wrapping_mul(7)) & 31
}

#[derive(Default)]
pub(super) struct BindingProofs<'a> {
    names: [&'a str; 32],
    valid: u32,
    pub(super) hits: usize,
}

impl<'a> BindingProofs<'a> {
    pub(super) const fn invalidate(&mut self) {
        self.valid = 0;
    }

    pub(super) fn unbound(&mut self, name: &'a str, check: impl FnOnce() -> bool) -> bool {
        let slot = binding_slot(name);
        let bit = 1 << slot;
        if self.valid & bit != 0 && self.names[slot] == name {
            self.hits += 1;
            return true;
        }
        if !check() {
            return false;
        }
        self.names[slot] = name;
        self.valid |= bit;
        true
    }
}

pub(super) fn ordinary_control(name: &str) -> bool {
    matches!(
        name,
        "frac"
            | "dfrac"
            | "tfrac"
            | "sqrt"
            | "sum"
            | "int"
            | "bar"
            | "hat"
            | "overline"
            | "alpha"
            | "beta"
            | "gamma"
            | "delta"
            | "theta"
            | "varepsilon"
            | "chi"
            | "varphi"
            | "Omega"
            | "rho"
            | "Gamma"
            | "to"
            | "times"
            | "cup"
            | "partial"
            | "in"
            | "lim"
            | "ln"
            | "exp"
            | "leqslant"
            | "geqslant"
            | "binom"
            | "dotsb"
            | "mathrm"
            | "boldsymbol"
            | "cdots"
            | "lambda"
            | "mu"
            | "sigma"
            | "pi"
            | "infty"
            | "quad"
            | "qquad"
            | "dotsc"
            | "cdot"
            | "leq"
            | "geq"
            | "sim"
            | "left"
            | "right"
            | "text"
            | "item"
            | "label"
            | "ref"
            | "{"
            | "}"
            | "\\"
    )
}

#[derive(Default)]
pub struct ControlRuns(Vec<u8>);

impl ControlRuns {
    pub(crate) fn extend(&mut self, text: &str, raw: &[SourceToken], restart: usize) {
        let ordinary = &mut self.0;
        let keep = ordinary
            .len()
            .min(raw.partition_point(|token| token.span.end <= restart));
        if keep == raw.len() && keep == ordinary.len() {
            return;
        }
        let boundary = keep.saturating_sub(usize::from(u8::MAX));
        for (index, length) in ordinary[boundary..keep].iter_mut().enumerate() {
            if boundary + index + usize::from(*length) > keep {
                *length = 1;
            }
        }
        ordinary.truncate(keep);
        ordinary.reserve(raw.len() - keep);
        let mut run = None;
        let mut depth = 0usize;
        for token in &raw[keep..] {
            let control = token.control(text);
            let eligible = control.is_some_and(|(name, _)| {
                ordinary_control(name) || crate::packages::math::is_sized_delimiter(name)
            });
            ordinary.push(u8::from(eligible));
            if let Some(first) = run {
                let valid = match token.kind {
                    SourceTokenKind::OpenGroup => {
                        depth += 1;
                        true
                    }
                    SourceTokenKind::CloseGroup if depth > 0 => {
                        depth -= 1;
                        true
                    }
                    SourceTokenKind::Text => {
                        let bytes = &text.as_bytes()[token.span.clone()];
                        !bytes.iter().any(|byte| matches!(byte, b'!' | b'`'))
                            && !bytes.windows(2).any(|pair| pair == b"^^")
                    }
                    SourceTokenKind::Space | SourceTokenKind::Newline => true,
                    _ => eligible,
                };
                if !valid || ordinary.len() - first > usize::from(u8::MAX) {
                    run = None;
                } else if depth == 0 && (eligible || token.kind == SourceTokenKind::CloseGroup) {
                    ordinary[first] = u8::try_from(ordinary.len() - first).expect("bounded run");
                }
            }
            if eligible && run.is_none() {
                run = Some(ordinary.len() - 1);
                depth = 0;
            }
        }
    }

    pub(crate) fn view<'a>(&'a self, raw: &'a [SourceToken]) -> ControlView<'a> {
        ControlView {
            raw,
            ordinary: &self.0,
        }
    }
}

#[derive(Clone, Copy)]
pub struct ControlView<'a> {
    raw: &'a [SourceToken],
    ordinary: &'a [u8],
}

impl ControlView<'_> {
    pub(super) fn ordinary_at(&self, cursor: usize, start: usize, end: usize) -> bool {
        self.ordinary.get(cursor).is_some_and(|&length| length != 0)
            && self.raw[cursor].span == (start..end)
    }

    pub(super) fn run_tail(&self, cursor: usize) -> Option<&[SourceToken]> {
        let length = usize::from(self.ordinary[cursor]);
        (length > 1).then(|| &self.raw[cursor + 1..cursor + length])
    }
}
