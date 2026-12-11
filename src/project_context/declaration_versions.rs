use super::DeclarationSnapshot;
use crate::config::{EnvironmentAlias, EnvironmentArguments, ImportedCommand, VerbatimTerminator};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

type History<T> = BTreeMap<String, Vec<(usize, BindingEdit<T>)>>;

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
    after
        .iter()
        .filter(|(name, value)| before.get(*name) != Some(value))
        .map(|(name, value)| (name, Some(value)))
        .chain(
            before
                .keys()
                .filter(|name| !after.contains_key(*name))
                .map(|name| (name, None)),
        )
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

#[derive(Serialize, Deserialize)]
pub(super) struct CheckpointDelta(
    Edits<Option<EnvironmentAlias>>,
    Edits<Option<EnvironmentArguments>>,
    Edits<bool>,
    Edits<ImportedCommand>,
    Edits<Option<VerbatimTerminator>>,
    Edits<Option<String>>,
);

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
        Self(
            edits(&before.0, &after.0),
            edits(&before.1, &after.1),
            edits(&before.2, &after.2),
            edits(&before.3, &after.3),
            edits(&before.4, &after.4),
            edits(&before.5, &after.5),
        )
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
        apply(self.0, &mut target.0);
        apply(self.1, &mut target.1);
        apply(self.2, &mut target.2);
        apply(self.3, &mut target.3);
        apply(self.4, &mut target.4);
        apply(self.5, &mut target.5);
    }
}

fn changes<T: Clone + PartialEq>(
    history: &History<T>,
    before: usize,
    after: usize,
    removed: Option<&T>,
) -> BTreeMap<String, T> {
    history
        .iter()
        .filter_map(|(name, values)| {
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
            Some((name.clone(), value.value().or(removed)?.clone()))
        })
        .collect()
}

impl DeclarationVersions {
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
            record(&mut self.aliases, version, &previous.0, &next.0);
            record(&mut self.arguments, version, &previous.1, &next.1);
            record(&mut self.packages, version, &previous.2, &next.2);
            record(&mut self.commands, version, &previous.3, &next.3);
            record(&mut self.verbatim, version, &previous.4, &next.4);
            record(&mut self.columns, version, &previous.5, &next.5);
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
