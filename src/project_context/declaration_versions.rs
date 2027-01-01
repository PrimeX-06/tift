use super::DeclarationSnapshot;
use crate::config::{EnvironmentAlias, EnvironmentArguments, ImportedCommand, VerbatimTerminator};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

type History<T> = BTreeMap<String, Vec<(usize, BindingEdit<T>)>>;

#[derive(Default)]
pub(super) struct DeclarationTimeline {
    pub(super) versions: DeclarationVersions,
    current: Arc<DeclarationSnapshot>,
}

pub(super) struct LoaderCheckpoint {
    pub(super) version: usize,
}

impl DeclarationTimeline {
    pub(super) fn record(&mut self, next: Arc<DeclarationSnapshot>) -> usize {
        self.versions.record(&mut self.current, next)
    }

    pub(super) fn checkpoint(&mut self, next: Arc<DeclarationSnapshot>) -> LoaderCheckpoint {
        LoaderCheckpoint {
            version: self.record(next),
        }
    }

    pub(super) fn finish(
        &mut self,
        checkpoint: &LoaderCheckpoint,
        next: Arc<DeclarationSnapshot>,
    ) -> Option<usize> {
        let after = self.record(next);
        self.versions
            .has_changes(checkpoint.version, after)
            .then_some(after)
    }
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct DeclarationVersions {
    latest: usize,
    aliases: History<Option<EnvironmentAlias>>,
    arguments: History<Option<EnvironmentArguments>>,
    packages: History<bool>,
    commands: History<ImportedCommand>,
    verbatim: History<Option<VerbatimTerminator>>,
    columns: History<Option<String>>,
}

fn record<T: PartialEq + Clone>(
    history: &mut History<T>,
    version: usize,
    before: &BTreeMap<String, T>,
    after: &BTreeMap<String, T>,
) {
    for (name, value) in differences(before, after) {
        history.entry(name.clone()).or_default().push((
            version,
            value.cloned().map_or(BindingEdit::Remove, BindingEdit::Set),
        ));
    }
}

fn differences<'a, T: PartialEq>(
    before: &'a BTreeMap<String, T>,
    after: &'a BTreeMap<String, T>,
) -> impl Iterator<Item = (&'a String, Option<&'a T>)> {
    let mut old = before.iter().peekable();
    let mut new = after.iter().peekable();
    std::iter::from_fn(move || {
        loop {
            match (old.peek().copied(), new.peek().copied()) {
                (None, None) => return None,
                (Some((name, _)), None) => {
                    old.next();
                    return Some((name, None));
                }
                (Some((name, _)), Some((next, _))) if name < next => {
                    old.next();
                    return Some((name, None));
                }
                (Some((name, previous)), Some((next, current))) if name == next => {
                    old.next();
                    new.next();
                    if previous != current {
                        return Some((next, Some(current)));
                    }
                }
                (_, Some((name, value))) => {
                    new.next();
                    return Some((name, Some(value)));
                }
            }
        }
    })
}

#[derive(Serialize, Deserialize)]
enum BindingEdit<T> {
    Set(T),
    Remove,
}

impl<T> BindingEdit<T> {
    const fn value(&self) -> Option<&T> {
        match self {
            Self::Set(value) => Some(value),
            Self::Remove => None,
        }
    }
}

type Edits<T> = Vec<(String, BindingEdit<T>)>;

pub(super) struct DeclarationView<'a> {
    aliases: &'a BTreeMap<String, Option<EnvironmentAlias>>,
    arguments: &'a BTreeMap<String, Option<EnvironmentArguments>>,
    packages: &'a BTreeMap<String, bool>,
    pub(super) commands: &'a BTreeMap<String, ImportedCommand>,
    verbatim: &'a BTreeMap<String, Option<VerbatimTerminator>>,
    columns: &'a BTreeMap<String, Option<String>>,
}

impl<'a> From<&'a DeclarationSnapshot> for DeclarationView<'a> {
    fn from(
        (aliases, arguments, packages, commands, verbatim, columns): &'a DeclarationSnapshot,
    ) -> Self {
        Self {
            aliases,
            arguments,
            packages,
            commands,
            verbatim,
            columns,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct CheckpointDelta {
    aliases: Edits<Option<EnvironmentAlias>>,
    arguments: Edits<Option<EnvironmentArguments>>,
    packages: Edits<bool>,
    commands: Edits<ImportedCommand>,
    verbatim: Edits<Option<VerbatimTerminator>>,
    columns: Edits<Option<String>>,
}

impl CheckpointDelta {
    pub(super) fn between(before: &DeclarationSnapshot, after: &DeclarationSnapshot) -> Self {
        fn edits<T: PartialEq + Clone>(
            before: &BTreeMap<String, T>,
            after: &BTreeMap<String, T>,
        ) -> Edits<T> {
            differences(before, after)
                .map(|(name, value)| {
                    (
                        name.clone(),
                        value.cloned().map_or(BindingEdit::Remove, BindingEdit::Set),
                    )
                })
                .collect()
        }
        let before = DeclarationView::from(before);
        let after = DeclarationView::from(after);
        Self {
            aliases: edits(before.aliases, after.aliases),
            arguments: edits(before.arguments, after.arguments),
            packages: edits(before.packages, after.packages),
            commands: edits(before.commands, after.commands),
            verbatim: edits(before.verbatim, after.verbatim),
            columns: edits(before.columns, after.columns),
        }
    }

    pub(super) fn apply(self, target: &mut DeclarationSnapshot) {
        fn apply<T>(edits: Edits<T>, target: &mut BTreeMap<String, T>) {
            for (name, edit) in edits {
                match edit {
                    BindingEdit::Set(value) => {
                        target.insert(name, value);
                    }
                    BindingEdit::Remove => {
                        target.remove(&name);
                    }
                }
            }
        }
        let (aliases, arguments, packages, commands, verbatim, columns) = target;
        apply(self.aliases, aliases);
        apply(self.arguments, arguments);
        apply(self.packages, packages);
        apply(self.commands, commands);
        apply(self.verbatim, verbatim);
        apply(self.columns, columns);
    }
}

fn net_edits<T: PartialEq>(
    history: &History<T>,
    before: usize,
    after: usize,
) -> impl Iterator<Item = (&String, Option<&T>)> {
    history.iter().filter_map(move |(name, values)| {
        let end = values.partition_point(|(version, _)| *version <= after);
        let (last, value) = values.get(end.checked_sub(1)?)?;
        if *last <= before {
            return None;
        }
        let start = values[..end].partition_point(|(version, _)| *version <= before);
        let previous = start
            .checked_sub(1)
            .and_then(|index| values[index].1.value());
        if previous == value.value() {
            return None;
        }
        Some((name, value.value()))
    })
}

fn changes<T: Clone + PartialEq>(
    history: &History<T>,
    before: usize,
    after: usize,
    removed: Option<&T>,
) -> BTreeMap<String, T> {
    net_edits(history, before, after)
        .filter_map(|(name, value)| Some((name.clone(), value.or(removed)?.clone())))
        .collect()
}

fn distribute<T: Clone + PartialEq>(
    history: &History<T>,
    loaders: &[super::LoaderChange],
    deltas: &mut [ImportDelta],
    removed: Option<&T>,
    field: impl Fn(&mut ImportDelta) -> &mut BTreeMap<String, T>,
) {
    for (name, edits) in history {
        let mut start = edits.partition_point(|(version, _)| *version <= loaders[0].before);
        while let Some((version, _)) = edits.get(start) {
            let index = loaders.partition_point(|change| change.after < *version);
            let Some(change) = loaders.get(index) else {
                break;
            };
            if *version <= change.before {
                start += 1 + edits[start + 1..].partition_point(|(at, _)| *at <= change.before);
                continue;
            }
            let end = start + 1 + edits[start + 1..].partition_point(|(at, _)| *at <= change.after);
            let previous = start
                .checked_sub(1)
                .and_then(|prior| edits[prior].1.value());
            let current = edits[end - 1].1.value();
            if current != previous
                && let Some(value) = current.or(removed)
            {
                field(&mut deltas[index]).insert(name.clone(), value.clone());
            }
            start = end;
        }
    }
}

#[derive(Default)]
pub(super) struct ImportDelta {
    aliases: BTreeMap<String, Option<EnvironmentAlias>>,
    arguments: BTreeMap<String, Option<EnvironmentArguments>>,
    packages: BTreeMap<String, bool>,
    commands: BTreeMap<String, ImportedCommand>,
    verbatim: BTreeMap<String, Option<VerbatimTerminator>>,
    columns: BTreeMap<String, Option<String>>,
}

impl From<DeclarationSnapshot> for ImportDelta {
    fn from(
        (aliases, arguments, packages, commands, verbatim, columns): DeclarationSnapshot,
    ) -> Self {
        Self {
            aliases,
            arguments,
            packages,
            commands,
            verbatim,
            columns,
        }
    }
}

impl ImportDelta {
    pub(super) fn apply(
        self,
        syntax: &mut crate::config::SyntaxConfig,
        at: usize,
        loader: Option<(String, usize)>,
    ) {
        if !self.columns.is_empty() {
            syntax
                .column_import_events
                .push(crate::config::ColumnImportEvent {
                    at,
                    loader: loader.clone(),
                    columns: self.columns,
                });
        }
        if !self.verbatim.is_empty() {
            syntax
                .verbatim_environment_events
                .push(crate::config::VerbatimEnvironmentEvent {
                    at,
                    loader: loader.clone(),
                    environments: self.verbatim,
                });
        }
        syntax
            .environment_alias_events
            .push(crate::config::EnvironmentAliasEvent {
                at,
                loader: loader.clone(),
                aliases: self.aliases,
            });
        syntax
            .environment_argument_events
            .push(crate::config::EnvironmentArgumentEvent {
                at,
                loader: loader.clone(),
                arguments: self.arguments,
            });
        syntax
            .package_load_events
            .push(crate::config::PackageLoadEvent {
                at,
                loader: loader.clone(),
                packages: self.packages,
            });
        syntax
            .command_import_events
            .push(crate::config::CommandImportEvent {
                at,
                loader,
                commands: self.commands,
            });
    }
}

impl DeclarationVersions {
    pub(super) fn has_verbatim(&self, entry: usize) -> bool {
        net_edits(&self.verbatim, 0, entry).any(|(_, value)| matches!(value, Some(Some(_))))
    }

    fn has_changes(&self, before: usize, after: usize) -> bool {
        after > before
            && (after - before == 1
                || net_edits(&self.aliases, before, after).next().is_some()
                || net_edits(&self.arguments, before, after).next().is_some()
                || net_edits(&self.packages, before, after).next().is_some()
                || net_edits(&self.commands, before, after).next().is_some()
                || net_edits(&self.verbatim, before, after).next().is_some()
                || net_edits(&self.columns, before, after).next().is_some())
    }

    pub(super) const fn contains(&self, version: usize) -> bool {
        version <= self.latest
    }

    pub(super) fn imports(&self, before: usize, after: usize) -> ImportDelta {
        self.changes(before, after).into()
    }

    pub(super) fn apply_loaders(
        &self,
        file: &super::FileImports,
        syntax: &mut crate::config::SyntaxConfig,
    ) {
        let loaders = &file.loaders;
        if loaders.len() < 2 || !file.valid_for(self) {
            for change in loaders {
                self.imports(change.before, change.after).apply(
                    syntax,
                    change.at,
                    change.loader.clone(),
                );
            }
            return;
        }
        let mut deltas = Vec::with_capacity(loaders.len());
        deltas.resize_with(loaders.len(), ImportDelta::default);
        distribute(&self.aliases, loaders, &mut deltas, Some(&None), |delta| {
            &mut delta.aliases
        });
        distribute(
            &self.arguments,
            loaders,
            &mut deltas,
            Some(&None),
            |delta| &mut delta.arguments,
        );
        distribute(&self.packages, loaders, &mut deltas, None, |delta| {
            &mut delta.packages
        });
        distribute(&self.commands, loaders, &mut deltas, None, |delta| {
            &mut delta.commands
        });
        distribute(&self.verbatim, loaders, &mut deltas, Some(&None), |delta| {
            &mut delta.verbatim
        });
        distribute(&self.columns, loaders, &mut deltas, Some(&None), |delta| {
            &mut delta.columns
        });
        for (change, delta) in loaders.iter().zip(deltas) {
            delta.apply(syntax, change.at, change.loader.clone());
        }
    }

    pub(super) fn record(
        &mut self,
        previous: &mut Arc<DeclarationSnapshot>,
        next: Arc<DeclarationSnapshot>,
    ) -> usize {
        if Arc::ptr_eq(previous, &next) {
            return self.latest;
        }
        let version = self.latest + 1;
        if **previous != *next {
            let before = DeclarationView::from(previous.as_ref());
            let after = DeclarationView::from(next.as_ref());
            record(&mut self.aliases, version, before.aliases, after.aliases);
            record(
                &mut self.arguments,
                version,
                before.arguments,
                after.arguments,
            );
            record(&mut self.packages, version, before.packages, after.packages);
            record(&mut self.commands, version, before.commands, after.commands);
            record(&mut self.verbatim, version, before.verbatim, after.verbatim);
            record(&mut self.columns, version, before.columns, after.columns);
            self.latest = version;
        }
        *previous = next;
        self.latest
    }

    pub(super) fn changes(&self, before: usize, after: usize) -> DeclarationSnapshot {
        if before == after {
            return DeclarationSnapshot::default();
        }
        (
            changes(&self.aliases, before, after, Some(&None)),
            changes(&self.arguments, before, after, Some(&None)),
            changes(&self.packages, before, after, None),
            changes(&self.commands, before, after, None),
            changes(&self.verbatim, before, after, Some(&None)),
            changes(&self.columns, before, after, Some(&None)),
        )
    }
}
