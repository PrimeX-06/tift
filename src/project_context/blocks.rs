use super::{InputGraph, LARGE_PROJECT_PREFIX, scalar_binding_command, syntax, trivia_end};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(super) enum Binding<Name> {
    Command(Name),
    Environment(Name),
    Condition(Name),
}

impl<Name> Binding<Name> {
    fn map<Other>(self, convert: impl FnOnce(Name) -> Other) -> Binding<Other> {
        match self {
            Self::Command(name) => Binding::Command(convert(name)),
            Self::Environment(name) => Binding::Environment(convert(name)),
            Self::Condition(name) => Binding::Condition(convert(name)),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum BlockBindings {
    Reads(Vec<Binding<String>>),
    Opaque(Vec<Binding<String>>),
}

enum Access<'a> {
    Read(Binding<&'a str>),
    Write(Binding<&'a str>),
}

fn control_name(name: &str) -> &str {
    name.strip_suffix('*')
        .filter(|base| !base.is_empty())
        .unwrap_or(name)
}

fn target<'a>(source: &'a str, name: &str, end: usize) -> Option<Binding<&'a str>> {
    if syntax::environment_factory(name) {
        let open = trivia_end(source, end);
        if source.as_bytes().get(open) == Some(&b'{') {
            let start = trivia_end(source, open + 1);
            let environment = source[start..].split_once('}')?.0.trim();
            return (!environment.is_empty() && !environment.contains(['\\', '{', '%']))
                .then_some(Binding::Environment(environment));
        }
    }
    let (command, _) = syntax::DeclarationEvent::target(source, end, true)?;
    let command = control_name(command);
    Some(if matches!(name, "newif" | "ltx@newif" | "newife") {
        Binding::Condition(command)
    } else {
        Binding::Command(command)
    })
}

pub(super) use syntax::BindingOperation as Operation;

fn requires_binding_scan(name: &str) -> bool {
    syntax::project_export_reader(name)
        || matches!(
            name,
            "count"
                | "dimen"
                | "skip"
                | "muskip"
                | "toks"
                | "globaldefs"
                | "advance"
                | "multiply"
                | "divide"
                | "expandafter"
                | "csdef"
                | "csgdef"
                | "csedef"
                | "csxdef"
                | "cslet"
                | "undef"
                | "csundef"
                | "csname"
        )
}

fn scan<'a>(
    source: &'a str,
    controls: Option<&mut dyn Iterator<Item = syntax::ProjectControl<'a>>>,
    check: bool,
    mut access: impl FnMut(Access<'a>) -> bool,
    mut observe: Option<&mut dyn FnMut(usize, Operation<'a>) -> bool>,
) -> bool {
    let mut cursor = 0;
    let mut check = check && !source.contains("^^");
    syntax::visit_project_controls(source, controls, |control| {
        let start = control.start;
        let end = control.end;
        let name = control_name(control.name);
        let environment = syntax::env_after_command(source, name, end);
        let (event, consumed) = control.binding_operation(source, environment);
        let definition = match &event {
            Operation::Define { name, .. } => Some(Binding::Command(*name)),
            _ => None,
        };
        if let Some(emit) = &mut observe {
            if !emit(cursor, Operation::Text(&source[cursor..start])) || !emit(start, event) {
                observe = None;
            }
            cursor = consumed;
        }
        if name.is_empty() {
            check = false;
            return end;
        }
        if let Some(binding) = definition {
            access(Access::Write(binding));
            check = false;
            return consumed;
        }
        if syntax::environment_factory(name) {
            if let Some(binding) = target(source, name, end) {
                access(Access::Write(binding));
            }
            check = false;
            return syntax::delayed_data_end(source, name, end).unwrap_or(consumed);
        }
        if scalar_binding_command(name)
            || crate::literal_expansion::definition_command(name)
            || matches!(
                name,
                "let"
                    | "futurelet"
                    | "ltx@newif"
                    | "newife"
                    | "NewCommandCopy"
                    | "RenewCommandCopy"
                    | "DeclareCommandCopy"
            )
        {
            if let Some(binding) = target(source, name, end) {
                access(Access::Write(binding));
            }
            check = false;
            if (name.ends_with("environment") || name.ends_with("Environment"))
                && let Some(declaration) =
                    syntax::source_environment_declaration(source, start, name, end)
            {
                return declaration.span.end;
            }
            return syntax::let_declaration_end(source, name, end).unwrap_or(consumed);
        } else if name.starts_with("cs_")
            && let Some((command, _, finish, _)) = syntax::command_copy(source, name, end)
        {
            access(Access::Write(Binding::Command(command)));
            check = false;
            return finish;
        }
        if syntax::reads_single_token(name) || matches!(name, "detokenize" | "showtokens" | "verb")
        {
            check = false;
            if name == "verb" {
                return syntax::inline_end(source, control.name, end).unwrap_or(end);
            }
            return syntax::primitive_data_end(source, control.name, end)
                .or_else(|| syntax::delayed_data_end(source, control.name, end))
                .unwrap_or(end);
        }
        if !check {
            return consumed;
        }
        if requires_binding_scan(name) || !access(Access::Read(Binding::Command(name))) {
            check = false;
        } else if matches!(name, "begin" | "end") {
            check = environment.is_some_and(|(name, _, _)| {
                !name.is_empty()
                    && !name.contains(['\\', '{', '%'])
                    && access(Access::Read(Binding::Environment(name)))
            });
        }
        consumed
    });
    if let Some(emit) = observe {
        emit(cursor, Operation::Text(&source[cursor..]));
    }
    check
}

impl BlockBindings {
    fn collect(source: &str) -> Self {
        Self::execute(source, None, None)
    }

    pub(super) fn execute<'a>(
        source: &'a str,
        prepared: Option<ControlTape<'a>>,
        observe: Option<&mut dyn FnMut(usize, Operation<'a>) -> bool>,
    ) -> Self {
        if let Some(tape) = prepared.filter(|tape| std::ptr::eq(tape.source, source)) {
            let mut controls = tape.spans.into_iter().map(|(start, end)| {
                let start = start as usize;
                let end = end as usize;
                syntax::ProjectControl {
                    start,
                    end,
                    name: &source[start + 1..end],
                }
            });
            Self::from_controls(source, Some(&mut controls), observe)
        } else {
            Self::from_controls(source, None, observe)
        }
    }

    fn from_controls<'a>(
        source: &'a str,
        controls: Option<&mut dyn Iterator<Item = syntax::ProjectControl<'a>>>,
        observe: Option<&mut dyn FnMut(usize, Operation<'a>) -> bool>,
    ) -> Self {
        let mut names = BTreeSet::new();
        let mut writing = false;
        let transparent = scan(
            source,
            controls,
            true,
            |event| {
                let binding = match event {
                    Access::Read(binding) => binding,
                    Access::Write(binding) => {
                        if !writing {
                            names.clear();
                            writing = true;
                        }
                        binding
                    }
                };
                names.insert(binding);
                true
            },
            observe,
        );
        if !transparent && !writing {
            return Self::Opaque(Vec::new());
        }
        let bindings = names
            .into_iter()
            .map(|name| name.map(str::to_owned))
            .collect();
        if transparent {
            Self::Reads(bindings)
        } else {
            Self::Opaque(bindings)
        }
    }

    fn apply(self, graph: &mut InputGraph) -> bool {
        match self {
            Self::Reads(names) => names.iter().all(|name| graph.unbound(name)),
            Self::Opaque(names) => {
                for binding in names {
                    graph.write_binding(binding);
                }
                false
            }
        }
    }
}

#[derive(Serialize, Deserialize)]
struct SegmentSummary {
    neutral: bool,
    bindings: BlockBindings,
}

pub(super) struct ControlTape<'a> {
    source: &'a str,
    spans: Vec<(u32, u32)>,
}

#[derive(Default)]
pub(super) struct SegmentPlan<'a> {
    pub(super) controls: Option<ControlTape<'a>>,
    pub(super) bindings: Option<BlockBindings>,
    pub(super) retain_options: bool,
    pub(super) extend: bool,
    pub(super) digest: Option<blake3::Hash>,
}

impl SegmentPlan<'_> {
    pub(super) fn literal_preview(
        &self,
        graph: &InputGraph,
        source: &str,
    ) -> Option<super::Config> {
        let BlockBindings::Opaque(targets) = self.bindings.as_ref()? else {
            return None;
        };
        if targets.is_empty()
            || !targets
                .iter()
                .all(|target| matches!(target, Binding::Command(_)))
        {
            return None;
        }
        let options = &graph.last_options.as_ref()?.options;
        let exports = graph.snapshots.at(graph.source.len());
        graph
            .declaration_index
            .preview_literal_commands(source, options, targets.len(), |name| {
                !graph.binding_targets.contains(name)
                    && exports.is_none_or(|state| {
                        !state.0.contains_key(name) && !state.3.contains_key(name)
                    })
                    && targets
                        .binary_search_by(|target| match target {
                            Binding::Command(command) => command.as_str().cmp(name),
                            _ => unreachable!(),
                        })
                        .is_ok()
            })
    }
}

impl InputGraph {
    pub(super) fn plan_segment<'a>(&mut self, source: &'a str) -> SegmentPlan<'a> {
        let Some(memo) = self
            .last_options
            .as_ref()
            .filter(|memo| memo.revision == self.revision)
        else {
            return SegmentPlan::default();
        };
        let extend = memo.reuse.can_extend();
        if !extend
            && (!self.source.ends_with('\n')
                || !source.bytes().all(|byte| byte.is_ascii_whitespace()))
        {
            return SegmentPlan::default();
        }
        if self.replay.recording() {
            let mut prepared = None;
            let neutral = memo.compiled.as_ref().is_some_and(|compiled| {
                syntax::inspect_declaration_segment(
                    source,
                    &memo.options,
                    compiled,
                    |raw, controls| {
                        if raw && u32::try_from(source.len()).is_ok() && !source.contains("^^") {
                            prepared = controls
                                .map(|control| {
                                    Some((
                                        u32::try_from(control.start).ok()?,
                                        u32::try_from(control.end).ok()?,
                                    ))
                                })
                                .collect::<Option<Vec<_>>>()
                                .map(|spans| ControlTape { source, spans });
                        }
                    },
                )
            });
            return SegmentPlan {
                controls: prepared,
                retain_options: neutral,
                extend: extend && neutral,
                ..Default::default()
            };
        }
        let cached = extend && source.len() >= LARGE_PROJECT_PREFIX && self.lazy_children;
        if cached {
            self.open_cache();
        }
        let memo = self
            .last_options
            .as_ref()
            .expect("current declaration memo");
        let mut digest = None;
        let key = self.cache.as_ref().filter(|_| cached).and_then(|cache| {
            let settings = super::analysis_key::fingerprint(&memo.options, false)?;
            let hash = blake3::hash(source.as_bytes());
            digest = Some(hash);
            Some(cache.key(19, &[settings, hash]))
        });
        let summary = key
            .as_ref()
            .and_then(|key| self.cache.as_ref()?.get::<SegmentSummary>(key))
            .unwrap_or_else(|| {
                let mut bindings = None;
                let neutral = memo.compiled.as_ref().is_some_and(|compiled| {
                    syntax::inspect_declaration_segment(
                        source,
                        &memo.options,
                        compiled,
                        |_, controls| {
                            bindings =
                                Some(BlockBindings::from_controls(source, Some(controls), None));
                        },
                    )
                });
                let summary = SegmentSummary {
                    neutral,
                    bindings: bindings.unwrap_or_else(|| BlockBindings::collect(source)),
                };
                if let (Some(cache), Some(key)) = (&mut self.cache, key) {
                    cache.put(key, &summary);
                }
                summary
            });
        SegmentPlan {
            controls: None,
            bindings: Some(summary.bindings),
            retain_options: summary.neutral,
            extend: extend && summary.neutral,
            digest,
        }
    }
    fn bound_command(&self, name: &str) -> bool {
        let (Some(memo), Some(state)) = (&self.last_options, self.snapshots.stable()) else {
            return true;
        };
        let syntax = &memo.options.syntax;
        self.binding_targets.contains(name)
            || syntax.commands.contains_key(name)
            || syntax.environment_aliases.contains_key(name)
            || syntax.inferred_environment_aliases.contains_key(name)
            || state.0.contains_key(name)
            || state.3.contains_key(name)
    }

    fn unbound(&self, binding: &Binding<impl AsRef<str>>) -> bool {
        let name = match binding {
            Binding::Command(name) => return !self.bound_command(name.as_ref()),
            Binding::Environment(name) => name.as_ref(),
            Binding::Condition(_) => return false,
        };
        let (Some(memo), Some(state)) = (&self.last_options, self.snapshots.stable()) else {
            return false;
        };
        let syntax = &memo.options.syntax;
        !syntax.environment_arguments.contains_key(name)
            && !syntax.inferred_environment_arguments.contains_key(name)
            && !state.1.contains_key(name)
            && !state.4.contains_key(name)
            && !self.bound_command(name)
            && !self.bound_command(&format!("end{name}"))
    }

    fn write_binding(&mut self, binding: Binding<String>) {
        let command = match binding {
            Binding::Command(name) => name,
            Binding::Environment(name) => {
                self.binding_targets.insert(format!("end{name}"));
                name
            }
            Binding::Condition(name) => {
                if let Some(flag) = name.strip_prefix("if") {
                    self.binding_targets.insert(format!("{flag}true"));
                    self.binding_targets.insert(format!("{flag}false"));
                }
                name
            }
        };
        self.binding_targets.insert(command);
    }

    fn scan_bindings(&mut self, source: &str, check: bool) -> bool {
        scan(
            source,
            None,
            check,
            |event| match event {
                Access::Read(binding) => self.unbound(&binding),
                Access::Write(binding) => {
                    self.write_binding(binding.map(str::to_owned));
                    false
                }
            },
            None,
        )
    }

    pub(super) fn append(&mut self, source: &str) {
        if !source.is_empty() {
            self.snapshots.advance(false);
        }
        self.append_preserving_exports(source);
    }

    pub(super) fn append_preserving_exports(&mut self, source: &str) {
        self.scan_bindings(source, false);
        self.publish_segment(source, false);
    }

    pub(super) fn append_block(
        &mut self,
        source: &str,
        neutral: bool,
        bindings: Option<BlockBindings>,
    ) {
        if source.is_empty() {
            self.publish_segment(source, false);
            return;
        }
        let whitespace = source.bytes().all(|byte| byte.is_ascii_whitespace());
        let independent = match bindings {
            Some(bindings) => bindings.apply(self),
            None => self.scan_bindings(source, neutral),
        };
        let stable = self.snapshots.stable().is_some() && neutral && independent;
        self.snapshots.advance(stable);
        let threshold = if whitespace {
            256
        } else {
            LARGE_PROJECT_PREFIX
        };
        self.publish_segment(source, stable && source.len() >= threshold);
    }
}
