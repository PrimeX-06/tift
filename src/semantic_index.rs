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

#[derive(Default)]
pub(crate) struct InvocationRules(HashMap<String, RuleVersions>);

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
    pub(crate) environment_arguments: HashMap<usize, EnvironmentArguments>,
    pub(crate) environment_header_starts: HashMap<usize, usize>,
    pub(crate) explicit_wrapper_ends: HashMap<usize, usize>,
    pub(crate) context: ContextIndex,
    pub(crate) conditionals: Vec<Conditional>,
    pub(crate) rules: Vec<SyntaxRule>,
    /// Where each spanless builtin rule first entered the ordered registry.
    pub(crate) builtin_first: HashMap<String, usize>,
    pub(crate) boundaries: HashMap<usize, EnvironmentAlias>,
    pub(crate) group_openers: HashSet<usize>,
    pub(crate) group_closers: HashSet<usize>,
    pub(crate) inline_math_shifts: HashSet<usize>,
    pub(crate) exported: BTreeMap<String, EnvironmentAlias>,
    pub(crate) exported_unknown: HashSet<String>,
    pub(crate) exported_environments: BTreeMap<String, Option<EnvironmentArguments>>,
    pub(crate) exported_verbatim: BTreeMap<String, Option<VerbatimTerminator>>,
    pub(crate) exported_commands: BTreeMap<String, ImportedCommand>,
    pub(crate) exported_columns: BTreeMap<String, Option<String>>,
    pub(crate) registry: HashMap<String, SyntaxRule>,
    pub(crate) invocations: Vec<InvocationRule>,
    pub(crate) invocation_arguments: HashMap<usize, Vec<ArgumentSlot>>,
    pub(crate) stored_arguments: Vec<Range<usize>>,
    pub(crate) inferred_math_signatures: HashMap<usize, (&'static str, &'static str)>,
    pub(crate) constructed: HashMap<usize, (String, usize)>,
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
            set("group openers", self.group_openers.iter()),
            set("group closers", self.group_closers.iter()),
            set("inline math shifts", self.inline_math_shifts.iter()),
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
        fn keys<T>(map: &mut HashMap<usize, T>, change: &SourceChange) {
            *map = map
                .drain()
                .map(|(at, value)| (change.position(at), value))
                .collect();
        }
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
        keys(&mut self.environment_arguments, change);
        keys(&mut self.environment_header_starts, change);
        keys(&mut self.explicit_wrapper_ends, change);
        keys(&mut self.boundaries, change);
        keys(&mut self.invocation_arguments, change);
        keys(&mut self.inferred_math_signatures, change);
        keys(&mut self.constructed, change);
        for set in [
            &mut self.group_openers,
            &mut self.group_closers,
            &mut self.inline_math_shifts,
        ] {
            *set = set.drain().map(|at| change.position(at)).collect();
        }
        self.context.project_positions(change);
    }
}
