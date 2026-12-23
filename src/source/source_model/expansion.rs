//! Definition provenance and bounded projection of single-call replacement texts.
use super::{Binding, Config, EnvironmentArguments, HashMap, syntax};
use crate::trivia;
use std::sync::Arc;

/// The meaning captured by a source binding, including copies made by TeX's let.
/// Indices address the declarations in the owning source model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BindingSite {
    /// A declaration in this snapshot.
    Declaration(usize),
    /// Each path assigned this name. The readers may still agree.
    Branches(Arc<[usize]>),
    /// A binding installed at a project loader.
    Import,
    /// A conditional assignment or a runtime operand.
    Uncertain,
    /// A binding without an available replacement text.
    Unknown,
}

/// Confidence in the particular syntactic fact being queried.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolution {
    /// The requested boundaries or projection are known.
    Resolved,
    /// Only a prefix is known.
    Partial,
    /// Alternative branches disagree on the reader.
    Ambiguous,
    /// The name has no visible declaration or built-in reader.
    UnknownCommand,
    /// The declaration has no statically known reader.
    UnknownSignature,
    /// Reading depends on an external or runtime value.
    Dynamic,
    /// An intentionally preserved region.
    Opaque,
    /// A delimiter or required argument is missing.
    Malformed,
    /// The expansion contains a recursive dependency.
    Cycle,
    /// The expansion reached its work bound.
    BudgetExceeded,
}

/// A single forwarded call. Slot numbers are zero-based and refer back
/// to the original call even when intermediate wrappers reorder operands.
#[derive(Clone, Debug)]
pub struct ExpansionStep {
    /// Name of the replacement command.
    pub target: Arc<str>,
    /// Its binding at the use site, if defined in the source or project.
    pub site: Option<BindingSite>,
    /// Source argument for each target slot. Constants and absent slots have no source.
    pub inputs: Vec<Option<usize>>,
}

/// A call's binding and the provable portion of its expansion.
#[derive(Clone, Debug)]
pub struct Expansion {
    /// Initial binding, before following any wrappers.
    pub site: BindingSite,
    /// Ordered forwarding chain.
    pub steps: Vec<ExpansionStep>,
    /// Why analysis stopped. Call boundaries have a separate resolution.
    pub resolution: Resolution,
    math: Option<(&'static str, &'static str)>,
}

pub(super) struct Forwarding {
    target: Arc<str>,
    operands: Vec<(u8, Option<usize>)>,
}

fn shape(signature: &EnvironmentArguments) -> Option<std::borrow::Cow<'_, str>> {
    if let Some(shape) = signature.signature.as_deref() {
        return Some(shape.into());
    }
    (signature.arguments <= 9).then(|| signature.slots().map(char::from).collect::<String>().into())
}

impl Forwarding {
    pub(super) fn parse(
        body: &str,
        command: &str,
        signature: Option<&EnvironmentArguments>,
    ) -> Option<Self> {
        if !matches!(
            command,
            "def"
                | "gdef"
                | "newcommand"
                | "renewcommand"
                | "providecommand"
                | "DeclareRobustCommand"
                | "NewDocumentCommand"
                | "RenewDocumentCommand"
                | "ProvideDocumentCommand"
                | "DeclareDocumentCommand"
        ) {
            return None;
        }
        let shape = shape(signature?)?;
        if !shape.bytes().all(|c| matches!(c, b'm' | b'o')) {
            return None;
        }
        let (target, mut cursor) = syntax::command_at(body, trivia::skip(body, 0))?;
        let mut operands = Vec::new();
        loop {
            cursor = trivia::skip(body, cursor);
            let Some(&open) = body.as_bytes().get(cursor) else {
                break;
            };
            if operands.len() == 9 {
                return None;
            }
            let (kind, close) = match open {
                b'{' => (b'm', b'}'),
                b'[' => (b'o', b']'),
                _ => return None,
            };
            let end = syntax::balanced_end(body, cursor, open, close)?;
            let value = &body[cursor + 1..end - 1];
            let slot = match value.as_bytes() {
                [b'#', number @ b'1'..=b'9'] if usize::from(number - b'1') < shape.len() => {
                    Some(usize::from(number - b'1'))
                }
                _ if !value.contains(['#', '\\', '%']) => None,
                _ => return None,
            };
            operands.push((kind, slot));
            cursor = end;
        }
        Some(Self {
            target: target.into(),
            operands,
        })
    }

    fn project(
        &self,
        target_shape: &str,
        prior: Option<&ExpansionStep>,
    ) -> Option<Vec<Option<usize>>> {
        let mut values = self.operands.iter().peekable();
        let mut inputs = Vec::new();
        for kind in target_shape.bytes() {
            if kind == b'o' && values.peek().is_none_or(|(k, _)| *k != b'o') {
                inputs.push(None);
                continue;
            }
            let &(actual, index) = values.next()?;
            if kind != actual {
                return None;
            }
            inputs.push(match (prior, index) {
                (Some(step), Some(slot)) => *step.inputs.get(slot)?,
                _ => index,
            });
        }
        values.next().is_none().then_some(inputs)
    }
}

impl Expansion {
    pub(super) fn resolve(
        binding: &Binding,
        bindings: &HashMap<String, Binding>,
        forwarding: &[Option<Forwarding>],
        config: &Config,
    ) -> Self {
        let mut evidence = Self {
            site: binding.site.clone(),
            steps: Vec::new(),
            math: None,
            resolution: match binding.site {
                BindingSite::Uncertain => Resolution::Dynamic,
                BindingSite::Branches(_) if binding.signature.is_none() => Resolution::Ambiguous,
                _ if binding.signature.is_none() => Resolution::UnknownSignature,
                _ => Resolution::Resolved,
            },
        };
        let mut current = &binding.site;
        while let BindingSite::Declaration(index) = current {
            let Some(Some(call)) = forwarding.get(*index) else {
                break;
            };
            if evidence.steps.len() == 64 {
                evidence.resolution = Resolution::BudgetExceeded;
                break;
            }
            let name = call.target.as_ref();
            let next = bindings.get(name);
            let builtin = if next.is_none() && !config.syntax.commands.contains_key(name) {
                crate::math_layout::command_signature(name)
            } else {
                None
            };
            let layout = if let Some(rule) = config.syntax.commands.get(name) {
                rule.signature.as_deref().map(std::borrow::Cow::Borrowed)
            } else if let Some(binding) = next {
                binding.signature.as_ref().and_then(shape)
            } else {
                builtin
                    .map(|s| s.shape)
                    .or(match name {
                        "includegraphics" => Some("oom"),
                        "textcolor" | "colorbox" => Some("omm"),
                        "href" => Some("omm"),
                        _ => None,
                    })
                    .map(std::borrow::Cow::Borrowed)
            };
            let Some(layout) = layout else {
                evidence.resolution = match next.map(|b| &b.site) {
                    Some(BindingSite::Branches(_)) => Resolution::Ambiguous,
                    Some(BindingSite::Uncertain) => Resolution::Dynamic,
                    Some(_) => Resolution::UnknownSignature,
                    None => Resolution::UnknownCommand,
                };
                break;
            };
            let Some(inputs) = call.project(&layout, evidence.steps.last()) else {
                evidence.resolution = Resolution::Partial;
                break;
            };
            let site = next.map(|b| &b.site);
            let cycle = site.is_some_and(|s| {
                matches!(s, BindingSite::Declaration(_))
                    && (s == &evidence.site
                        || evidence
                            .steps
                            .iter()
                            .any(|step| step.site.as_ref() == Some(s)))
            });
            if let Some(signature) = builtin
                && binding.signature.as_ref().and_then(shape).as_deref() == Some(signature.shape)
                && inputs.iter().copied().eq((0..inputs.len()).map(Some))
            {
                evidence.math = Some((signature.shape, signature.domains));
            }
            evidence.steps.push(ExpansionStep {
                target: Arc::clone(&call.target),
                site: site.cloned(),
                inputs,
            });
            if cycle {
                evidence.resolution = Resolution::Cycle;
                break;
            }
            let Some(site) = site else { break };
            current = site;
        }
        evidence
    }

    pub(super) const fn math_signature(&self) -> Option<(&'static str, &'static str)> {
        self.math
    }
}
