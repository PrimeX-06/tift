//! Source-ordered package and environment context shared by syntax consumers.

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;

use super::authoring::Ifdraft;

/// Recognizes a package filename after an input command and returns the
/// package name and the byte offset immediately after the filename.
pub fn input_package_at(source: &str, end: usize) -> Option<(&'static str, usize)> {
    let cursor = crate::trivia::skip(source, end);
    let input = source[cursor..]
        .split(|ch: char| ch.is_whitespace() || ch == '%')
        .next()?;
    crate::syntax::input_package(input).map(|package| (package, cursor + input.len()))
}

/// Records the package loads and enclosing environments visible at source offsets.
#[derive(Debug, Clone, Default)]
pub struct ContextIndex {
    packages: HashMap<String, Vec<PackageState>>,
    package_filter: crate::name_filter::NameFilter,
    environments: Vec<EnvironmentChange>,
    stack: Vec<String>,
    imports: HashMap<usize, BTreeMap<String, bool>>,
    todonotes_disabled: bool,
    ifdraft: Option<Ifdraft>,
    local_loader_seen: bool,
}

#[derive(Debug, Clone)]
struct EnvironmentChange {
    at: usize,
    enclosing: Option<String>,
}

#[derive(Debug, Clone)]
struct PackageState {
    at: usize,
    definite: Option<usize>,
}

/// A view of the package index at a single command invocation.
#[derive(Clone, Copy)]
pub struct InvocationContext<'a> {
    index: &'a ContextIndex,
    at: usize,
}

impl InvocationContext<'_> {
    pub(crate) fn has_package(&self, name: &str) -> bool {
        self.package_position(name).is_some()
    }

    pub(crate) fn package_position(&self, name: &str) -> Option<usize> {
        if !self.index.package_filter.may_contain(name) {
            return None;
        }
        let events = self.index.packages.get(name)?;
        if let Some(last) = events.last().filter(|last| last.at <= self.at) {
            return last.definite;
        }
        let end = events.partition_point(|event| event.at <= self.at);
        end.checked_sub(1).and_then(|index| events[index].definite)
    }

    pub(crate) fn possibly_has_package(&self, name: &str) -> bool {
        self.index.package_filter.may_contain(name)
            && self
                .index
                .packages
                .get(name)
                .is_some_and(|events| events.first().is_some_and(|event| event.at <= self.at))
    }

    pub(crate) fn environment(&self) -> Option<&str> {
        if let Some(change) = self
            .index
            .environments
            .last()
            .filter(|change| change.at <= self.at)
        {
            return change.enclosing.as_deref();
        }
        let end = self
            .index
            .environments
            .partition_point(|change| change.at <= self.at);
        end.checked_sub(1)
            .and_then(|index| self.index.environments[index].enclosing.as_deref())
    }
}

impl ContextIndex {
    fn record_environment(&mut self, at: usize) {
        self.environments.push(EnvironmentChange {
            at,
            enclosing: self.stack.last().cloned(),
        });
    }

    pub(crate) fn remove_inner_environments(&mut self, body: &Range<usize>) {
        self.environments
            .retain(|change| change.at <= body.start || change.at >= body.end);
    }

    pub(crate) fn insert_inner_environments(
        &mut self,
        at: usize,
        local: &Self,
        parent: Option<&str>,
    ) {
        let start = self.environments.partition_point(|change| change.at <= at);
        self.environments.splice(
            start..start,
            local.environments.iter().map(|change| EnvironmentChange {
                at: at + change.at,
                enclosing: change.enclosing.as_deref().or(parent).map(str::to_owned),
            }),
        );
    }

    pub(crate) fn project_positions(&mut self, change: &crate::source_document::SourceChange) {
        for events in self.packages.values_mut() {
            for event in events {
                event.at = change.position(event.at);
                event.definite = event.definite.map(|at| change.position(at));
            }
        }
        for environment in &mut self.environments {
            environment.at = change.position(environment.at);
        }
        self.imports = self
            .imports
            .drain()
            .map(|(at, value)| (change.position(at), value))
            .collect();
    }
    pub(crate) fn with_config(
        config: &crate::Config,
        loader_positions: Option<&crate::source_model::LoaderPositions>,
    ) -> Self {
        let mut context = Self::default();
        if config.syntax.package_load_events.is_empty() {
            return context;
        }
        for event in &config.syntax.package_load_events {
            if let Some(loader) = &event.loader {
                if let Some(at) = loader_positions
                    .and_then(|positions| positions.get(loader))
                    .map(|span| span.start)
                {
                    context.imports.entry(at).or_default().extend(
                        event
                            .packages
                            .iter()
                            .map(|(name, &certain)| (name.clone(), certain)),
                    );
                }
            } else {
                context.local_loader_seen |= !event.packages.is_empty();
                context.inject(0, &event.packages);
            }
        }
        context
    }

    pub(crate) fn export_packages(&self) -> BTreeMap<String, bool> {
        self.packages
            .iter()
            .filter_map(|(name, events)| {
                events
                    .last()
                    .map(|event| (name.clone(), event.definite.is_some()))
            })
            .collect()
    }

    pub(crate) fn inject(&mut self, at: usize, packages: &BTreeMap<String, bool>) {
        for (name, &certain) in packages {
            self.load(name, at, certain);
        }
    }

    fn load(&mut self, name: &str, at: usize, certain: bool) {
        if name == "tex-live-zh-cn" {
            self.load("tex-live", at, certain);
        }
        self.package_filter.insert(name);
        let events = self.packages.entry(name.into()).or_default();
        let definite = if certain {
            Some(at)
        } else {
            events.last().and_then(|event| event.definite)
        };
        events.push(PackageState { at, definite });
    }
    pub(crate) const fn at(&self, at: usize) -> InvocationContext<'_> {
        InvocationContext { index: self, at }
    }

    pub(crate) fn skip_environment(&mut self, name: &str, end: usize) {
        if self
            .stack
            .last()
            .is_some_and(|environment| environment == name)
        {
            self.stack.pop();
            self.record_environment(end);
        }
    }

    pub(crate) fn observe_environment(&mut self, name: &str, begin: bool, at: usize) {
        if begin {
            self.stack.push(name.into());
            self.record_environment(at);
        } else {
            self.skip_environment(name, at);
        }
    }

    /// Call from the existing semantic token walk, after literal/disabled
    /// contents and declaration bodies have been excluded.
    pub(crate) fn observe(
        &mut self,
        source: &str,
        name: &str,
        start: usize,
        end: usize,
        certain: bool,
    ) {
        self.observe_reader(source, name, start..end, certain, false, || false);
    }

    pub(crate) fn observe_reader(
        &mut self,
        source: &str,
        name: &str,
        command: std::ops::Range<usize>,
        certain: bool,
        top_level: bool,
        original_binding: impl FnOnce() -> bool,
    ) -> Option<usize> {
        let std::ops::Range { start, end } = command;
        let imported = self.imports.remove(&start);
        let local_loader = imported.is_some();
        self.local_loader_seen |= local_loader;
        if let Some(packages) = imported {
            for (package, loaded) in packages {
                self.load(&package, start, certain && loaded);
            }
        }
        if name == "missingfigure" {
            return (self.todonotes_disabled && original_binding())
                .then(|| super::authoring::disabled_missingfigure_end(source, end))
                .flatten();
        }
        if self.todonotes_disabled
            && super::authoring::missingfigure_binding_uncertain(source, name, end)
        {
            self.todonotes_disabled = false;
        }
        if name == "input"
            && let Some((package, at)) = input_package_at(source, end)
        {
            self.load(package, at, certain);
        }
        if matches!(
            name,
            "usepackage"
                | "RequirePackage"
                | "RequirePackageWithOptions"
                | "documentclass"
                | "LoadClass"
                | "LoadClassWithOptions"
        ) {
            let mut cursor = crate::trivia::skip(source, end);
            let mut options = "";
            if source.as_bytes().get(cursor) == Some(&b'[') {
                let finish = crate::syntax::balanced_end(source, cursor, b'[', b']')?;
                options = &source[cursor + 1..finish - 1];
                cursor = crate::trivia::skip(source, finish);
            }
            let finish = crate::syntax::balanced_end(source, cursor, b'{', b'}')?;
            let package = source[cursor + 1..finish - 1].trim_ascii();
            if certain
                && top_level
                && !local_loader
                && matches!(name, "usepackage" | "RequirePackage")
                && matches!(package, "ifdraft" | "todonotes")
                && !self.packages.contains_key(package)
                && original_binding()
            {
                if package == "ifdraft"
                    && !self.local_loader_seen
                    && !source[start..finish].contains("^^")
                {
                    self.ifdraft = Ifdraft::load(&source[..start], options, finish);
                } else if package == "todonotes"
                    && super::authoring::explicitly_disables_todonotes(options)
                {
                    self.todonotes_disabled = !source[..start].contains("missingfigure")
                        && !source[..start].contains("\\csname");
                }
            }
            for package in source[cursor + 1..finish - 1].split(',').map(str::trim) {
                if !package.is_empty()
                    && package
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
                {
                    self.load(package, finish, certain);
                    if package == "compsci"
                        && !options.split(',').any(|opt| opt.trim() == "hyperlatex")
                    {
                        self.load("compsci-shortverb", finish, certain);
                    }
                    if package == "codedescribe" {
                        let mut listing = true;
                        for option in options.split(',') {
                            let (key, value) = option.split_once('=').unwrap_or((option, "true"));
                            if matches!(key.trim(), "nolisting" | "no listing") {
                                listing = value.trim() == "false";
                            }
                        }
                        if listing {
                            self.load("codelisting", finish, certain);
                        }
                    }
                }
            }
        } else if let Some((environment, begin, finish)) =
            crate::syntax::env_after_command(source, name, end)
        {
            if begin {
                self.stack.push(environment.into());
                self.record_environment(finish);
            } else if self.stack.last().is_some_and(|value| value == environment) {
                self.stack.pop();
                self.record_environment(start);
            }
        }
        None
    }

    pub(crate) fn ifdraft_branch(
        &mut self,
        source: &str,
        name: &str,
        command: Range<usize>,
    ) -> Option<(Range<usize>, usize)> {
        let mut state = self.ifdraft.take()?;
        let result = state.branch(source, name, command)?;
        self.ifdraft = Some(state);
        Some(result)
    }
}
