//! Source-ordered meanings, branch joins and bounded expansion of static names.
use super::{Call, Range, Reader, cst::Cst, expl3_semantics, syntax, trivia};
use std::{collections::HashMap, sync::Arc};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    MissingArgument,
    Dynamic,
    Cycle,
    Budget,
    Conflict,
    UnknownDelimiter,
    Caller,
    CallbackInput,
    Malformed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Binding {
    pub reader: Reader,
    pub at: usize,
    pub body: Option<Range<usize>>,
    pub value: Option<String>,
    pub conflict: bool,
}

impl Binding {
    pub const fn new(reader: Reader, at: usize) -> Self {
        Self {
            reader,
            at,
            body: None,
            value: None,
            conflict: false,
        }
    }
}

type Frame = Arc<HashMap<String, Binding>>;
#[derive(Clone)]
pub(super) struct Symbols(Vec<Frame>);
impl Default for Symbols {
    fn default() -> Self {
        Self(vec![Frame::default()])
    }
}

impl Symbols {
    pub fn enter(&mut self) {
        self.0.push(Frame::default());
    }
    pub fn leave(&mut self) {
        if self.0.len() > 1 {
            self.0.pop();
        }
    }
    pub fn get(&self, name: &str) -> Option<&Binding> {
        self.0.iter().rev().find_map(|frame| frame.get(name))
    }
    pub fn bind(&mut self, name: String, binding: Binding, global: bool) {
        let mut index = self.0.len() - 1;
        if global {
            index = 0;
            for frame in &mut self.0[1..] {
                if frame.contains_key(&name) {
                    Arc::make_mut(frame).remove(&name);
                }
            }
        }
        Arc::make_mut(&mut self.0[index]).insert(name, binding);
    }
    pub fn join(&mut self, other: &Self, at: usize) {
        for (index, frame) in self.0.iter_mut().enumerate() {
            let right = other.0.get(index);
            if right.is_some_and(|f| Arc::ptr_eq(f, frame)) {
                continue;
            }
            let keys: Vec<_> = frame
                .keys()
                .chain(right.into_iter().flat_map(|f| f.keys()))
                .cloned()
                .collect();
            for key in keys {
                let left = frame.get(&key);
                let next = right.and_then(|f| f.get(&key));
                if left == next {
                    continue;
                }
                let mut result = Binding::new(Reader::Unknown, at);
                if let (Some(a), Some(b)) = (left, next)
                    && a.reader == b.reader
                    && !a.conflict
                    && !b.conflict
                {
                    result.reader = a.reader.clone();
                    if a.value == b.value {
                        result.value.clone_from(&a.value);
                    }
                    if a.body == b.body {
                        result.body.clone_from(&a.body);
                    }
                } else {
                    result.conflict = true;
                }
                Arc::make_mut(frame).insert(key, result);
            }
        }
    }

    pub fn expand(&self, text: &str) -> Result<String, Reason> {
        self.expand_inner(text, &mut Vec::new(), &mut 4096)
    }
    fn expand_inner(
        &self,
        text: &str,
        stack: &mut Vec<usize>,
        budget: &mut usize,
    ) -> Result<String, Reason> {
        *budget = budget.checked_sub(text.len() + 1).ok_or(Reason::Budget)?;
        if stack.len() >= 24 {
            return Err(Reason::Budget);
        }
        let mut result = String::new();
        let mut i = 0;
        while i < text.len() {
            i = trivia::skip(text, i);
            if i == text.len() {
                break;
            }
            if let Some((name, end)) = syntax::command_at(text, i) {
                i = end;
                if name == "tl_use:N" || name == "int_use:N" {
                    continue;
                }
                let binding = self.get(name).ok_or(Reason::Dynamic)?;
                if stack.contains(&binding.at) {
                    return Err(Reason::Cycle);
                }
                stack.push(binding.at);
                let value = binding.value.as_deref().ok_or(Reason::Dynamic)?;
                result.push_str(&self.expand_inner(value, stack, budget)?);
                stack.pop();
            } else {
                let ch = text[i..].chars().next().unwrap();
                if matches!(ch, '#' | '{' | '}' | '~' | '\\') {
                    return Err(Reason::Dynamic);
                }
                i += ch.len_utf8();
                result.push(ch);
            }
        }
        Ok(result)
    }
}

#[derive(Debug, Default, Clone)]
pub struct Meaning {
    pub binding: Option<usize>,
    pub target: Option<String>,
    pub via: Vec<usize>,
    pub inputs: Vec<Range<usize>>,
    pub projections: Vec<Projection>,
    pub cases: Vec<CaseArm>,
    pub issue: Option<Reason>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaseArm {
    pub test: Range<usize>,
    pub body: Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Projection {
    pub parameter: Range<usize>,
    pub index: usize,
}

pub(super) fn contents(source: &str, range: &Range<usize>) -> Range<usize> {
    if range.len() >= 2
        && source[range.clone()].starts_with('{')
        && source[range.clone()].ends_with('}')
    {
        range.start + 1..range.end - 1
    } else {
        range.clone()
    }
}

pub(super) fn operand<'s>(source: &'s str, call: &Call, slot: usize) -> Option<&'s str> {
    Some(source[contents(source, &call.arguments.get(slot)?.range)].trim())
}

impl Meaning {
    #[expect(
        clippy::too_many_lines,
        reason = "Call resolution applies symbol and argument rules in precedence order."
    )]
    pub(super) fn resolve(&mut self, source: &str, call: &Call, symbols: &Symbols, cst: &Cst) {
        let mut target = match call.name {
            "use:c" => match symbols.expand(operand(source, call, 0).unwrap_or_default()) {
                Ok(value) => Some(value),
                Err(reason) => {
                    self.issue = Some(reason);
                    None
                }
            },
            "exp_after:wN" | "exp_after:w" => operand(source, call, 1)
                .and_then(|s| s.strip_prefix('\\'))
                .map(str::to_owned),
            _ if matches!(call.base, "exp_args" | "exp_last_unbraced") => operand(source, call, 0)
                .and_then(|s| s.strip_prefix('\\'))
                .map(str::to_owned),
            _ => None,
        };
        if let Some(ref name) = target {
            self.binding = symbols.get(name).map(|b| b.at);
            self.inputs = call
                .arguments
                .iter()
                .skip(if call.name == "exp_after:wN" { 2 } else { 1 })
                .map(|a| a.range.clone())
                .collect();
            self.target = target;
            return;
        }
        let mut args: Option<Vec<Range<usize>>> = None;
        loop {
            let name = target.as_deref().unwrap_or(call.name);
            let Some(binding) = symbols.get(name) else {
                break;
            };
            if self.via.contains(&binding.at) {
                self.issue = Some(Reason::Cycle);
                break;
            }
            if self.via.len() >= 24 {
                self.issue = Some(Reason::Budget);
                break;
            }
            let Some(body) = &binding.body else { break };
            self.via.push(binding.at);
            let at = trivia::skip_until(source, body.start, body.end);
            let Some((callee, end)) = syntax::command_at(&source[..body.end], at) else {
                break;
            };
            // A forwarding edge must account for the whole replacement. An
            // adjacent statement is never another input to the first call.
            let reader = symbols
                .get(callee)
                .map_or_else(|| Reader::named(callee), |b| b.reader.clone());
            let mut actual = reader.read(source, cst, callee, end, body.end);
            if actual.is_none()
                && symbols.get(callee).is_none()
                && let Some((base, sig)) = expl3_semantics::split_name(callee)
                && let Some(head) = sig
                    .strip_suffix("TF")
                    .or_else(|| sig.strip_suffix(['T', 'F']))
                && call.signature.ends_with(&sig[head.len()..])
            {
                actual = Reader::named(&format!("{base}:{head}"))
                    .read(source, cst, callee, end, body.end);
            }
            let Some(actual) =
                actual.filter(|a| trivia::skip_until(source, a.end, body.end) == body.end)
            else {
                break;
            };
            let mut forwarded = Vec::new();
            for arg in &actual.arguments {
                let inner = contents(source, &arg.range);
                let value = source[inner.clone()].trim();
                let origin = if let Some(n) = value
                    .strip_prefix('#')
                    .and_then(|v| v.parse::<usize>().ok())
                {
                    let caller_arguments = args.get_or_insert_with(|| {
                        call.arguments.iter().map(|a| a.range.clone()).collect()
                    });
                    let Some(range) = n.checked_sub(1).and_then(|k| caller_arguments.get(k)) else {
                        break;
                    };
                    range.clone()
                } else {
                    inner
                };
                forwarded.push(origin);
            }
            if forwarded.len() != actual.arguments.len() {
                break;
            }
            if callee == "use:c"
                && let Some(first) = forwarded.first()
            {
                match symbols.expand(&source[contents(source, first)]) {
                    Ok(value) => target = Some(value),
                    Err(reason) => self.issue = Some(reason),
                }
                self.inputs = forwarded;
                break;
            }
            target = Some(callee.into());
            self.inputs = forwarded.clone();
            args = Some(forwarded);
        }
        self.target = target;
    }
}
