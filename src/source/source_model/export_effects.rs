use super::{
    Binding, Config, Declaration, EnvironmentArguments, ExportProgress, HashMap, ReaderSettings,
    Replacement,
};
use crate::packages::context::InvocationContext;
use std::cell::RefCell;
use std::sync::Arc;

const MAX_ENTRIES: u8 = 128;
const MAX_READS: usize = 16;
const MAX_DECLARATION: usize = 4096;

#[derive(Default)]
pub(super) struct Effects {
    settings: Option<Arc<ReaderSettings>>,
    entries: HashMap<u8, Effect>,
}

struct Effect {
    key: blake3::Hash,
    input: Option<EnvironmentArguments>,
    reads: Observations,
    write: Binding,
}

const fn slot(key: &blake3::Hash) -> u8 {
    key.as_bytes()[0] % MAX_ENTRIES
}

impl Effects {
    pub(super) fn prepare(&mut self, config: &Config) -> Arc<ReaderSettings> {
        if let Some(settings) = &self.settings
            && settings.matches(config)
        {
            return Arc::clone(settings);
        }
        self.entries.clear();
        let settings = Arc::new(ReaderSettings::from(config));
        self.settings = Some(Arc::clone(&settings));
        settings
    }

    pub(super) fn key(
        source: &str,
        command: &str,
        declaration: &Declaration,
    ) -> Option<blake3::Hash> {
        let body = &source[declaration.body.clone()];
        if declaration.span.len() > MAX_DECLARATION || !body.contains('\\') {
            return None;
        }
        let mut key = blake3::Hasher::new();
        key.update(&command.len().to_le_bytes());
        key.update(command.as_bytes());
        key.update(&body.len().to_le_bytes());
        key.update(&declaration.name.len().to_le_bytes());
        key.update(declaration.name.as_bytes());
        key.update(source[declaration.span.clone()].as_bytes());
        Some(key.finalize())
    }

    pub(super) fn replay(
        &self,
        key: blake3::Hash,
        declaration: &Declaration,
        body: &str,
        context: &InvocationContext<'_>,
        bindings: &HashMap<String, Binding>,
        progress: &mut ExportProgress,
    ) -> Option<Binding> {
        let effect = self.entries.get(&slot(&key))?;
        (effect.key == key
            && effect.input == declaration.signature
            && effect.reads.bindings.iter().all(|(name, prior)| {
                let current = bindings.get(name);
                progress.binding_hits += usize::from(current.is_some());
                progress.binding_misses += usize::from(current.is_none());
                current == prior.as_ref()
            })
            && effect
                .reads
                .context
                .iter()
                .all(|read| read.matches(body, context)))
        .then(|| effect.write.clone())
    }

    pub(super) fn publish(
        &mut self,
        key: blake3::Hash,
        input: Option<EnvironmentArguments>,
        reads: Reads<'_>,
        write: &Binding,
        progress: &mut ExportProgress,
    ) {
        let Some(reads) = reads.observed.into_inner() else {
            return;
        };
        let hits = reads
            .bindings
            .iter()
            .filter(|(_, binding)| binding.is_some())
            .count();
        progress.binding_hits += hits;
        progress.binding_misses += reads.bindings.len() - hits;
        self.entries.insert(
            slot(&key),
            Effect {
                key,
                input,
                reads,
                write: write.clone(),
            },
        );
    }
}

pub(super) trait Lookup {
    fn get(&self, name: &str) -> Option<&Binding>;
    fn contains_key(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    fn observe(&self, _read: ContextRead) {}

    fn path_literal(&self, context: &InvocationContext<'_>) -> bool {
        let literal = path_literal(context);
        self.observe(ContextRead::Path(literal));
        literal
    }

    fn data_end(
        &self,
        body: &str,
        name: &str,
        end: usize,
        context: &InvocationContext<'_>,
    ) -> Option<usize> {
        let result = data_end(body, name, end, context);
        self.observe(ContextRead::Data {
            start: end - name.len(),
            end,
            result,
        });
        result
    }
}

impl Lookup for HashMap<String, Binding> {
    fn get(&self, name: &str) -> Option<&Binding> {
        Self::get(self, name)
    }
}

fn path_literal(context: &InvocationContext<'_>) -> bool {
    (context.has_package("url") || context.has_package("hyperref"))
        && !context.possibly_has_package("tikz")
}

fn data_end(body: &str, name: &str, end: usize, context: &InvocationContext<'_>) -> Option<usize> {
    crate::packages::command_data_ranges_in_context(body, name, end, context)
        .and_then(|ranges| ranges.last().map(|range| range.end))
}

pub(super) enum ContextRead {
    Path(bool),
    Data {
        start: usize,
        end: usize,
        result: Option<usize>,
    },
}

impl ContextRead {
    fn matches(&self, body: &str, context: &InvocationContext<'_>) -> bool {
        match *self {
            Self::Path(previous) => path_literal(context) == previous,
            Self::Data { start, end, result } => {
                data_end(body, &body[start..end], end, context) == result
            }
        }
    }
}

#[derive(Default)]
struct Observations {
    bindings: Vec<(String, Option<Binding>)>,
    context: Vec<ContextRead>,
}

fn compact(binding: &Binding) -> bool {
    let fits = |text: &String| text.len() <= 256;
    binding.condition.as_ref().is_none_or(fits)
        && binding
            .signature
            .as_ref()
            .and_then(|value| value.signature.as_ref())
            .is_none_or(fits)
        && match &binding.replacement {
            Replacement::Forward(name) => fits(name),
            Replacement::Boundary(alias) | Replacement::SpacedEnd(alias) => {
                fits(&alias.environment)
            }
            Replacement::ConstructedWrapper { .. }
            | Replacement::NamedWrapper(_)
            | Replacement::EnvironmentTemplate(_)
            | Replacement::Column(_)
            | Replacement::WrappedEnvironment(_)
            | Replacement::RestartEnvironment(_)
            | Replacement::RestartVia { .. } => false,
            _ => true,
        }
}

pub(super) struct Reads<'a> {
    bindings: &'a HashMap<String, Binding>,
    observed: RefCell<Option<Observations>>,
}

impl<'a> Reads<'a> {
    pub(super) fn new(bindings: &'a HashMap<String, Binding>, enabled: bool) -> Self {
        Self {
            bindings,
            observed: RefCell::new(enabled.then(Observations::default)),
        }
    }
}

impl Lookup for Reads<'_> {
    fn observe(&self, read: ContextRead) {
        let mut observed = self.observed.borrow_mut();
        if let Some(entries) = &mut *observed {
            if entries.context.len() >= MAX_READS {
                *observed = None;
            } else {
                entries.context.push(read);
            }
        }
    }

    fn get(&self, name: &str) -> Option<&Binding> {
        let binding = self.bindings.get(name);
        let mut observed = self.observed.borrow_mut();
        if let Some(entries) = &mut *observed
            && !entries.bindings.iter().any(|(key, _)| key == name)
        {
            if entries.bindings.len() >= MAX_READS
                || name.len() > 256
                || !binding.is_none_or(compact)
            {
                *observed = None;
            } else {
                entries.bindings.push((name.to_owned(), binding.cloned()));
            }
        }
        binding
    }
}
