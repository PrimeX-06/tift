//! Source-ordered declarations, scopes, and semantic lookup tables.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use crate::config::{EnvironmentAlias, EnvironmentArguments, ImportedCommand, VerbatimTerminator};
use crate::packages::context::ContextIndex;
use crate::source_document::SourceChange;
use crate::source_model::{
    Conditional, Declaration, EnvironmentDeclaration, InvocationRule, MeaningRef, ResolvedRule,
    RuleOrigin, SyntaxRule,
};
use crate::syntax::xparse::ArgumentSlot;

#[derive(Debug, Clone)]
pub struct PositionMap<T>(Vec<(usize, T)>);

impl<T> Default for PositionMap<T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<T> PositionMap<T> {
    pub(crate) fn get(&self, at: usize) -> Option<&T> {
        let index = self.0.binary_search_by_key(&at, |entry| entry.0).ok()?;
        Some(&self.0[index].1)
    }

    pub(crate) fn contains_key(&self, at: usize) -> bool {
        self.get(at).is_some()
    }

    pub(crate) const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn last_position(&self) -> Option<usize> {
        self.0.last().map(|entry| entry.0)
    }

    pub(crate) fn insert(&mut self, at: usize, value: T) {
        if self.0.last().is_none_or(|entry| entry.0 < at) {
            self.0.push((at, value));
        } else {
            match self.0.binary_search_by_key(&at, |entry| entry.0) {
                Ok(index) => self.0[index].1 = value,
                Err(index) => self.0.insert(index, (at, value)),
            }
        }
    }

    fn values_mut(&mut self) -> impl Iterator<Item = &mut T> {
        self.0.iter_mut().map(|entry| &mut entry.1)
    }

    fn project_keys(&mut self, change: &SourceChange) {
        let start = self.0.partition_point(|entry| entry.0 < change.old.end);
        for (at, _) in &mut self.0[start..] {
            *at = change.position(*at);
        }
    }

    #[cfg(debug_assertions)]
    fn iter(&self) -> impl Iterator<Item = (&usize, &T)> {
        self.0.iter().map(|entry| (&entry.0, &entry.1))
    }
}

impl<T> From<HashMap<usize, T>> for PositionMap<T> {
    fn from(map: HashMap<usize, T>) -> Self {
        let mut entries: Vec<_> = map.into_iter().collect();
        entries.sort_unstable_by_key(|entry| entry.0);
        Self(entries)
    }
}

#[derive(Default)]
pub struct InvocationRules(HashMap<String, RuleVersions>);

struct RuleVersions {
    first: Arc<ResolvedRule>,
    additional: Vec<Arc<ResolvedRule>>,
}

impl InvocationRules {
    pub(crate) fn resolve(
        &mut self,
        name: &str,
        meaning: MeaningRef<'_>,
        origin: RuleOrigin,
    ) -> Arc<ResolvedRule> {
        let build = || {
            Arc::new(ResolvedRule {
                name: name.into(),
                meaning: meaning.into(),
                origin,
            })
        };
        if let Some(versions) = self.0.get_mut(name) {
            if let Some(rule) = std::iter::once(&versions.first)
                .chain(&versions.additional)
                .find(|rule| rule.origin == origin && MeaningRef::from(&rule.meaning) == meaning)
            {
                return Arc::clone(rule);
            }
            let rule = build();
            versions.additional.push(Arc::clone(&rule));
            return rule;
        }
        let rule = build();
        self.0.insert(
            name.into(),
            RuleVersions {
                first: Arc::clone(&rule),
                additional: Vec::new(),
            },
        );
        rule
    }
}

/// Semantic facts indexed by original byte offsets, alongside final exported bindings.
#[derive(Debug, Clone)]
pub struct SemanticIndex {
    pub(crate) declarations: Vec<Declaration>,
    pub(crate) environment_declarations: Vec<EnvironmentDeclaration>,
    pub(crate) environment_declaration_names: HashSet<String>,
    /// Scoped signature and whether the opening reads a standard theorem note.
    pub(crate) environment_arguments: PositionMap<(EnvironmentArguments, bool)>,
    pub(crate) environment_header_starts: PositionMap<usize>,
    pub(crate) explicit_wrapper_ends: PositionMap<usize>,
    pub(crate) context: ContextIndex,
    pub(crate) conditionals: Vec<Conditional>,
    pub(crate) rules: Vec<SyntaxRule>,
    /// Where each spanless builtin rule first entered the ordered registry.
    pub(crate) builtin_first: HashMap<String, usize>,
    pub(crate) boundaries: PositionMap<EnvironmentAlias>,
    pub(crate) spaced_list_openers: PositionMap<()>,
    pub(crate) group_openers: PositionMap<()>,
    pub(crate) group_closers: PositionMap<()>,
    pub(crate) inline_math_shifts: PositionMap<()>,
    pub(crate) exported: BTreeMap<String, EnvironmentAlias>,
    pub(crate) exported_unknown: HashSet<String>,
    pub(crate) exported_environments: BTreeMap<String, Option<EnvironmentArguments>>,
    pub(crate) exported_verbatim: BTreeMap<String, Option<VerbatimTerminator>>,
    pub(crate) exported_commands: BTreeMap<String, ImportedCommand>,
    pub(crate) exported_columns: BTreeMap<String, Option<String>>,
    pub(crate) registry: HashMap<String, SyntaxRule>,
    pub(crate) invocations: Vec<InvocationRule>,
    pub(crate) invocation_arguments: PositionMap<Vec<ArgumentSlot>>,
    pub(crate) stored_arguments: Vec<Range<usize>>,
    pub(crate) inferred_math_signatures: PositionMap<(&'static str, &'static str)>,
    pub(crate) constructed: PositionMap<(String, usize)>,
    pub(crate) opaque: Vec<Range<usize>>,
    pub(crate) protected: Vec<Range<usize>>,
    pub(crate) document_class: Option<String>,
}

impl SemanticIndex {
    /// Order-independent description of every positioned semantic fact.
    #[cfg(debug_assertions)]
    pub(crate) fn fingerprint(&self) -> Vec<String> {
        use std::fmt::Debug;

        fn map<K: Debug, V: Debug>(name: &str, entries: impl Iterator<Item = (K, V)>) -> String {
            let mut entries: Vec<_> = entries.map(|(k, v)| format!("{k:?}={v:?}")).collect();
            entries.sort_unstable();
            format!("{name}: {entries:?}")
        }
        fn set<K: Debug>(name: &str, entries: impl Iterator<Item = K>) -> String {
            map(name, entries.map(|k| (k, ())))
        }
        vec![
            format!("declarations: {:?}", self.declarations),
            format!(
                "environment declarations: {:?}",
                self.environment_declarations
            ),
            set(
                "environment names",
                self.environment_declaration_names.iter(),
            ),
            map("environment arguments", self.environment_arguments.iter()),
            map("environment headers", self.environment_header_starts.iter()),
            map("wrapper ends", self.explicit_wrapper_ends.iter()),
            format!("conditionals: {:?}", self.conditionals),
            format!("rules: {:?}", self.rules),
            map("builtin first", self.builtin_first.iter()),
            map("boundaries", self.boundaries.iter()),
            map("spaced list openers", self.spaced_list_openers.iter()),
            map("group openers", self.group_openers.iter()),
            map("group closers", self.group_closers.iter()),
            map("inline math shifts", self.inline_math_shifts.iter()),
            format!("exported: {:?}", self.exported),
            set("exported unknown", self.exported_unknown.iter()),
            format!("exported environments: {:?}", self.exported_environments),
            format!("exported verbatim: {:?}", self.exported_verbatim),
            format!("exported commands: {:?}", self.exported_commands),
            format!("exported columns: {:?}", self.exported_columns),
            map("registry", self.registry.iter()),
            format!("invocations: {:?}", self.invocations),
            map("invocation arguments", self.invocation_arguments.iter()),
            format!("stored arguments: {:?}", self.stored_arguments),
            map("math signatures", self.inferred_math_signatures.iter()),
            map("constructed", self.constructed.iter()),
            format!("opaque: {:?}", self.opaque),
            format!("protected: {:?}", self.protected),
            format!("document class: {:?}", self.document_class),
        ]
    }

    /// Updates a settled index after a text reader emitted no semantic events.
    pub(crate) fn project_text(&mut self, change: &SourceChange) {
        if change.old.end == change.new.end {
            return;
        }
        for declaration in &mut self.declarations {
            change.project(&mut declaration.span);
            change.project(&mut declaration.body);
        }
        for declaration in &mut self.environment_declarations {
            change.project(&mut declaration.span);
            for body in &mut declaration.bodies {
                change.project(body);
            }
        }
        for conditional in &mut self.conditionals {
            change.project(&mut conditional.span);
            for branch in &mut conditional.branches {
                change.project(branch);
            }
        }
        for rule in self.rules.iter_mut().chain(self.registry.values_mut()) {
            if let Some(range) = &mut rule.span {
                change.project(range);
            }
        }
        for invocation in &mut self.invocations {
            change.project(&mut invocation.span);
        }
        debug_assert!(
            self.invocations
                .is_sorted_by(|left, right| left.span.start < right.span.start)
        );
        for at in self.builtin_first.values_mut() {
            *at = change.position(*at);
        }
        for range in self
            .stored_arguments
            .iter_mut()
            .chain(&mut self.opaque)
            .chain(&mut self.protected)
        {
            change.project(range);
        }
        for slots in self.invocation_arguments.values_mut() {
            for slot in slots {
                change.project(&mut slot.range);
                change.project(&mut slot.body);
            }
        }
        for end in self
            .environment_header_starts
            .values_mut()
            .chain(self.explicit_wrapper_ends.values_mut())
        {
            *end = change.position(*end);
        }
        for (_, end) in self.constructed.values_mut() {
            *end = change.position(*end);
        }
        self.environment_arguments.project_keys(change);
        self.environment_header_starts.project_keys(change);
        self.explicit_wrapper_ends.project_keys(change);
        self.boundaries.project_keys(change);
        self.spaced_list_openers.project_keys(change);
        self.invocation_arguments.project_keys(change);
        self.inferred_math_signatures.project_keys(change);
        self.constructed.project_keys(change);
        self.group_openers.project_keys(change);
        self.group_closers.project_keys(change);
        self.inline_math_shifts.project_keys(change);
        self.context.project_positions(change);
    }
}
