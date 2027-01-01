use crate::syntax::{self, CompiledSyntax, conditions};
use regex::Regex;
use std::sync::LazyLock;

const MAX_CLOSES: usize = 2048;

pub(super) struct Window {
    pub(super) limit: usize,
    pub(super) may_construct: bool,
    pub(super) last_condition: usize,
    pub(super) visited: usize,
}

impl Window {
    pub(super) const fn new(limit: usize, may_construct: bool) -> Self {
        Self {
            limit,
            may_construct,
            last_condition: usize::MAX,
            visited: 0,
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct ClosingIndex {
    closes: Vec<usize>,
    constructed_end: Option<usize>,
}

impl ClosingIndex {
    pub(super) fn extend(&mut self, source: &str, restart: usize) {
        static MARKERS: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"\\(?:fi|MH_fi:|csname)").expect("conditional closing spellings")
        });
        if self.closes.len() > MAX_CLOSES || self.constructed_end.is_some() {
            return;
        }
        self.closes
            .truncate(self.closes.partition_point(|&at| at < restart));
        for marker in MARKERS.find_iter(&source[restart..]) {
            if marker.as_str() == r"\csname" {
                self.constructed_end = Some(restart + marker.end());
                break;
            }
            let at = restart + marker.start();
            if syntax::command_at(source, at).is_some_and(|(name, _)| {
                conditions::canonical_condition_control(name.trim_end_matches('*')) == "fi"
            }) {
                self.closes.push(at);
                if self.closes.len() > MAX_CLOSES {
                    break;
                }
            }
        }
    }

    pub(super) fn token_start_limit(&self, source: &str, compiled: &CompiledSyntax) -> usize {
        if source.len() < 32 * 1024
            || !source.ends_with('\n')
            || !compiled.specials.is_empty()
            || self.closes.len() > MAX_CLOSES
            || self.constructed_end.is_some_and(|end| end <= source.len())
        {
            return source.len();
        }
        let count = self.closes.partition_point(|&at| at < source.len());
        self.closes[..count].last().map_or(0, |&at| at + 1)
    }
}

pub(super) struct EnvironmentBranch<'source> {
    pub(super) start: usize,
    allows_or: bool,
    entered: Vec<Vec<&'source str>>,
    outcomes: Vec<Vec<&'source str>>,
    has_alternative: bool,
    has_else: bool,
}

impl<'source> EnvironmentBranch<'source> {
    pub(super) fn new(start: usize, name: &str, states: &[Vec<&'source str>]) -> Self {
        Self {
            start,
            allows_or: !syntax::primitive_condition(name) || syntax::case_condition(name),
            entered: states.to_vec(),
            outcomes: Vec::new(),
            has_alternative: false,
            has_else: false,
        }
    }

    pub(super) fn switch(&mut self, base: &str, states: &mut Vec<Vec<&'source str>>) -> bool {
        if self.has_else || base == "or" && !self.allows_or {
            return false;
        }
        self.outcomes.append(states);
        states.clone_from(&self.entered);
        self.has_alternative = true;
        self.has_else = base == "else";
        true
    }

    pub(super) fn finish(mut self, mut states: Vec<Vec<&'source str>>) -> Vec<Vec<&'source str>> {
        self.outcomes.append(&mut states);
        if !self.has_alternative {
            self.outcomes.append(&mut self.entered);
        }
        self.outcomes.sort();
        self.outcomes.dedup();
        self.outcomes
    }
}

pub(super) fn close_environment(states: &mut Vec<Vec<&str>>, name: &str, in_branch: bool) -> bool {
    let matching = states
        .iter()
        .filter(|s| s.last().is_some_and(|current| *current == name))
        .count();
    if matching == 0 || matching != states.len() && !in_branch {
        return false;
    }
    states.retain(|state| state.last().is_some_and(|current| *current == name));
    for state in states {
        state.pop();
    }
    true
}

#[derive(Default)]
pub(super) struct Balance {
    groups: Vec<bool>,
    math: Vec<&'static str>,
    specials: Vec<usize>,
    invalid: bool,
}

impl Balance {
    pub(super) fn reset(&mut self) {
        self.groups.clear();
        self.math.clear();
        self.specials.clear();
        self.invalid = false;
    }

    pub(super) const fn complete(&self) -> bool {
        !self.invalid && self.groups.is_empty() && self.math.is_empty() && self.specials.is_empty()
    }

    pub(super) fn observe(&mut self, kind: &syntax::TokenKind, command: &str, width: usize) {
        use syntax::TokenKind;
        if self.invalid {
            return;
        }
        match kind {
            TokenKind::OpenBrace => self.groups.push(false),
            TokenKind::CloseBrace => self.invalid = self.groups.pop() != Some(false),
            TokenKind::Command => match command {
                "bgroup" => self.groups.push(false),
                "begingroup" => self.groups.push(true),
                "egroup" => self.invalid = self.groups.pop() != Some(false),
                "endgroup" => self.invalid = self.groups.pop() != Some(true),
                "[" => self.math.push("displayMath"),
                "(" => self.math.push("inlineMath"),
                "]" => self.invalid = self.math.pop() != Some("displayMath"),
                ")" => self.invalid = self.math.pop() != Some("inlineMath"),
                _ => (),
            },
            TokenKind::Math => {
                let delimiter = if width == 2 { "$$" } else { "$" };
                if self.math.last() == Some(&delimiter) {
                    self.math.pop();
                } else {
                    self.math.push(delimiter);
                }
            }
            TokenKind::SpecialBegin(rule) => self.specials.push(*rule),
            TokenKind::SpecialEnd(rule) => self.invalid = self.specials.pop() != Some(*rule),
            _ => (),
        }
    }
}
