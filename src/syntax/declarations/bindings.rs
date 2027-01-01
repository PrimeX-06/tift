use super::{Arc, BTreeMap, CommandRule, Config, ContextDeclaration, Range, syntax};

const PAGE_SIZE: usize = 64;

#[derive(Clone, PartialEq, Eq)]
struct Binding {
    name: String,
    span: Option<Range<usize>>,
    rule: Option<CommandRule>,
}

impl Binding {
    fn new(declaration: ContextDeclaration, conditional: bool, config: &Config) -> Self {
        let name = declaration.name;
        let signature = declaration
            .arguments
            .and_then(|arguments| arguments.signature);
        let rule = if config.syntax.commands.contains_key(&name) || name == "pie" && !conditional {
            None
        } else if !conditional && let Some(signature) = signature {
            let required = signature.strip_prefix('o').unwrap_or(&signature);
            Some(if required.bytes().all(|slot| slot == b'm') {
                CommandRule {
                    arguments: Some(required.len()),
                    optional_arguments: signature.starts_with('o'),
                    ..Default::default()
                }
            } else {
                CommandRule {
                    signature: Some(signature),
                    ..Default::default()
                }
            })
        } else {
            syntax::context_builtin_command(&name).then(|| CommandRule {
                optional_arguments: true,
                ..Default::default()
            })
        };
        Self {
            name,
            span: (!conditional).then_some(declaration.span),
            rule,
        }
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct CommandBindings {
    pages: Arc<Vec<Arc<Vec<Binding>>>>,
    count: usize,
}

impl CommandBindings {
    pub(super) const fn len(&self) -> usize {
        self.count
    }

    pub(super) fn estimated_bytes(&self) -> usize {
        self.pages.iter().fold(
            self.pages.capacity() * size_of::<Arc<Vec<Binding>>>(),
            |bytes, page| bytes.saturating_add(page.capacity() * size_of::<Binding>()),
        )
    }

    fn page(&self, name: &str) -> usize {
        self.pages
            .partition_point(|page| page.last().is_some_and(|last| last.name.as_str() < name))
    }

    fn get(&self, name: &str) -> Option<&Binding> {
        let page = self.pages.get(self.page(name))?;
        let index = page
            .binary_search_by(|entry| entry.name.as_str().cmp(name))
            .ok()?;
        Some(&page[index])
    }

    pub(super) fn contains(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    pub(super) fn record(
        &mut self,
        declaration: ContextDeclaration,
        conditional: bool,
        config: &Config,
    ) {
        let binding = Binding::new(declaration, conditional, config);
        let index = self
            .page(&binding.name)
            .min(self.pages.len().saturating_sub(1));
        let pages = Arc::make_mut(&mut self.pages);
        if pages.is_empty() {
            pages.push(Arc::new(vec![binding]));
            self.count += 1;
            return;
        }
        let page = Arc::make_mut(&mut pages[index]);
        match page.binary_search_by(|entry| entry.name.cmp(&binding.name)) {
            Ok(slot) => page[slot] = binding,
            Err(slot) => {
                page.insert(slot, binding);
                self.count += 1;
            }
        }
        if page.len() > PAGE_SIZE {
            let next = page.split_off(PAGE_SIZE / 2);
            pages.insert(index + 1, Arc::new(next));
        }
    }

    fn entries(&self) -> impl Iterator<Item = &Binding> {
        self.pages.iter().flat_map(|page| page.iter())
    }

    pub(super) fn spans(&self) -> impl Iterator<Item = (&Range<usize>, bool, &str)> {
        self.entries()
            .filter_map(|entry| Some((entry.span.as_ref()?, false, entry.name.as_str())))
    }

    pub(super) fn apply(&self, commands: &mut BTreeMap<String, CommandRule>) {
        let inferred = self.entries().filter_map(|entry| {
            let rule = entry.rule.as_ref()?;
            Some((entry.name.clone(), rule.clone()))
        });
        if commands.is_empty() {
            *commands = inferred.collect();
        } else {
            commands.extend(inferred);
        }
    }
}
