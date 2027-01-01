//! Shared package-rule declarations and invocation-source checks for argument layout.

use crate::source_analysis::SourceAnalysis;
use crate::source_model::RuleOrigin;
use crate::{CompiledConfig, syntax};
use std::ops::Range;

pub(super) struct PackageRule<K: 'static> {
    pub command: &'static str,
    pub package: &'static str,
    pub signature: &'static str,
    pub kind: K,
}

// Compile literal command dispatch to a match, rather than searching the rule
// table for every token. Both activation and metadata come from this declaration.
macro_rules! package_rules {
    ($lookup:ident, $active:ident, $kind:ty; $(
        $command:literal => ($package:literal, $signature:literal, $value:expr)
    ),+ $(,)?) => {
        fn $lookup(name: &str) -> Option<&'static $crate::argument_layout::command_rules::PackageRule<$kind>> {
            match name {
                $($command => Some(&$crate::argument_layout::command_rules::PackageRule {
                    command: $command,
                    package: $package,
                    signature: $signature,
                    kind: $value,
                }),)+
                _ => None,
            }
        }

        fn $active(source: &str) -> bool {
            const COMMANDS: &[&str] = &[$(concat!("\\", $command)),+];
            COMMANDS.iter().any(|name| source.contains(name))
        }
    };
}

pub(super) use package_rules;

pub(super) struct PackageCalls<'a, 's> {
    pub source: &'s str,
    pub config: &'a CompiledConfig,
    pub analysis: &'a SourceAnalysis<'s>,
    pub protected: &'a [Range<usize>],
}

impl PackageCalls<'_, '_> {
    pub fn builtin(&self, at: usize, name: &str, package: &str) -> bool {
        let settings = &self.config.config;
        !self.analysis.declared_commands().contains(name)
            && !settings.syntax.commands.contains_key(name)
            && !settings.protect.commands.iter().any(|key| key == name)
            && self
                .analysis
                .model()
                .invocation_rule(at)
                .is_none_or(|rule| rule.origin == RuleOrigin::Builtin)
            && self
                .analysis
                .model()
                .invocation_context_at(at)
                .has_package(package)
    }

    pub fn conditional(&self, at: usize) -> bool {
        self.analysis
            .model()
            .conditionals()
            .iter()
            .any(|branch| branch.span.contains(&at))
    }

    pub fn standalone(&self, at: usize, name: &str, package: &str) -> bool {
        self.source[syntax::line_start(self.source, at)..at]
            .trim_matches([' ', '\t'])
            .is_empty()
            && super::protected_at(at, self.protected).is_none()
            && !self.analysis.has_translation_risk()
            && self.builtin(at, name, package)
            && !self.conditional(at)
    }
}

/// A merged protection span may cover adjacent operands, but must begin and
/// end at operand boundaries. This does not authorize touching the separators.
pub(super) fn operand_protection(
    protected: &[Range<usize>],
    groups: &[Range<usize>],
    call: Range<usize>,
) -> bool {
    let first = protected.partition_point(|span| span.end <= call.start);
    protected[first..]
        .iter()
        .take_while(|span| span.start < call.end)
        .all(|span| {
            groups.iter().any(|group| group.start == span.start)
                && groups.iter().any(|group| group.end == span.end)
        })
}
