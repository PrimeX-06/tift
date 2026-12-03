use crate::syntax::{self, CompiledSyntax, conditions};
use regex::Regex;
use std::sync::LazyLock;

const MAX_CLOSES: usize = 2048;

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

pub(super) struct EnvironmentBranch {
    pub(super) start: usize,
    name: String,
    entered: Vec<Vec<String>>,
    outcomes: Vec<Vec<String>>,
    has_alternative: bool,
    has_else: bool,
}

impl EnvironmentBranch {
    pub(super) fn new(start: usize, name: &str, states: &[Vec<String>]) -> Self {
        Self {
            start,
            name: name.into(),
            entered: states.to_vec(),
            outcomes: Vec::new(),
            has_alternative: false,
            has_else: false,
        }
    }

    pub(super) fn switch(&mut self, base: &str, states: &mut Vec<Vec<String>>) -> bool {
        if self.has_else
            || base == "or"
                && syntax::primitive_condition(&self.name)
                && !syntax::case_condition(&self.name)
        {
            return false;
        }
        self.outcomes.append(states);
        states.clone_from(&self.entered);
        self.has_alternative = true;
        self.has_else = base == "else";
        true
    }

    pub(super) fn finish(mut self, mut states: Vec<Vec<String>>) -> Vec<Vec<String>> {
        self.outcomes.append(&mut states);
        if !self.has_alternative {
            self.outcomes.append(&mut self.entered);
        }
        self.outcomes.sort();
        self.outcomes.dedup();
        self.outcomes
    }
}

pub(super) fn close_environment(
    states: &mut Vec<Vec<String>>,
    name: &str,
    in_branch: bool,
) -> bool {
    let matching = states
        .iter()
        .filter(|s| s.last().is_some_and(|n| n == name))
        .count();
    if matching == 0 || matching != states.len() && !in_branch {
        return false;
    }
    states.retain(|state| state.last().is_some_and(|n| n == name));
    for state in states {
        state.pop();
    }
    true
}
