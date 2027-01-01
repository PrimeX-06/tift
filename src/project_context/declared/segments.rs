use super::super::blocks::{BlockBindings, ControlTape, Operation};
use super::super::{
    DeclarationSnapshot, FileImports, OriginalBytes, ProjectDocumentEnd, SegmentStorage,
};
use super::{FileRead, Manifest, PreparedGraph, Replay, Sources};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

#[derive(Serialize, Deserialize)]
pub(super) struct Part {
    file: usize,
    start: usize,
    bytes: Range<usize>,
    passive: bool,
    terminal: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    blocks: Option<Box<Blocks>>,
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Layout {
    parts: Vec<Part>,
    restarts: Vec<usize>,
    frozen: BTreeMap<usize, FrozenPart>,
    end: usize,
    #[serde(skip)]
    frontier: Frontier,
}

#[derive(Serialize, Deserialize)]
enum FrozenPart {
    Digest([u8; 32]),
    EndInput(usize),
}

impl From<blake3::Hash> for FrozenPart {
    fn from(hash: blake3::Hash) -> Self {
        Self::Digest(hash.into())
    }
}

fn stopped_text(bytes: &[u8], at: usize) -> Option<std::borrow::Cow<'_, str>> {
    let text = std::str::from_utf8(bytes).ok()?;
    let stop = super::super::FileStop::literal(text, at)?;
    Some(super::super::project_file_segment(text, 0, Some(stop)))
}

#[derive(Default, Clone, Copy)]
enum Frontier {
    #[default]
    Ready,
    Open(usize),
    Blocked {
        first: usize,
        at: usize,
    },
}

impl Frontier {
    const fn first_uncommitted(self) -> Option<usize> {
        match self {
            Self::Ready => None,
            Self::Open(first) | Self::Blocked { first, .. } => Some(first),
        }
    }

    const fn recording(self) -> bool {
        !matches!(self, Self::Blocked { .. })
    }
}

fn prose(text: &str) -> bool {
    let mut word = false;
    for ch in text.chars() {
        match ch {
            'a'..='z' | 'A'..='Z' | '一'..='鿿' => word = true,
            ' '
            | '\t'
            | '\n'
            | '\r'
            | '0'..='9'
            | '.'
            | ','
            | ';'
            | '?'
            | '!'
            | '-'
            | ':'
            | '，'
            | '。'
            | '；'
            | '、'
            | '：'
            | '？'
            | '！'
            | '（'
            | '）' => (),
            _ => return false,
        }
    }
    word && !text.contains("tift:")
}

#[derive(Serialize, Deserialize)]
struct Blocks {
    isolated: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    groups: Vec<usize>,
    digest: [u8; 32],
    gaps: Vec<Range<usize>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    effects: Vec<Effect>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    definitions: Vec<DefinitionSlot>,
}

#[derive(Serialize, Deserialize)]
struct DefinitionSlot {
    gap: usize,
    writer: Location,
    interface: Interface,
    scoped: bool,
    digest: [u8; 32],
    until: Location,
    readers: Box<[Location]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expansion: Option<Box<[u8; 32]>>,
    observations: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Location {
    part: u32,
    event: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Version {
    generation: u32,
    literal: bool,
    unary: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Dependency {
    Presence,
    Invocation,
    Expansion,
    Present,
}

impl Dependency {
    fn accepts(self, value: Option<Version>) -> bool {
        match self {
            Self::Presence => value.is_none(),
            Self::Present => value.is_some(),
            Self::Invocation => value.is_some_and(|version| version.literal || version.unary),
            Self::Expansion => value.is_none_or(|version| version.literal),
        }
    }
}

#[derive(Serialize, Deserialize)]
enum Effect {
    Read(u32, Option<Version>, Dependency, std::num::NonZeroU32),
    Write(
        u32,
        Option<Version>,
        #[serde(skip)] Option<Box<DefinitionSite>>,
    ),
}

#[derive(Default)]
pub(super) struct Bindings {
    symbols: BTreeMap<String, u32>,
    values: Vec<Option<Version>>,
    generation: u32,
    continuation: Option<Arc<Vec<Scope>>>,
    inherited: Option<Inherited>,
}

struct Inherited {
    options: Arc<crate::Config>,
    exports: Arc<DeclarationSnapshot>,
}

impl Inherited {
    fn contains(&self, name: &str) -> bool {
        let syntax = &self.options.syntax;
        self.exports.0.contains_key(name)
            || self.exports.3.contains_key(name)
            || syntax.commands.contains_key(name)
            || syntax.environment_aliases.contains_key(name)
            || syntax.inferred_environment_aliases.contains_key(name)
            || syntax.conditions.iter().any(|condition| condition == name)
            || self
                .options
                .protect
                .commands
                .iter()
                .any(|command| command == name)
    }
}

type Scope = Arc<BTreeMap<u32, Option<Version>>>;

#[derive(Default)]
struct Delta {
    writes: BTreeMap<u32, Option<Version>>,
    scopes: Arc<Vec<Scope>>,
    effects: Vec<Effect>,
}

impl Delta {
    fn value(&self, key: u32, base: &Bindings) -> Option<Version> {
        self.writes
            .get(&key)
            .copied()
            .unwrap_or(base.values[key as usize])
    }

    fn read(&mut self, base: &Bindings, key: u32, kind: Dependency) -> Option<()> {
        let value = self.value(key, base);
        if !kind.accepts(value) {
            return None;
        }
        if let Some(Effect::Read(last, seen, prior, count)) = self.effects.last_mut()
            && *last == key
            && *seen == value
            && *prior == kind
            && let Some(next) = count.checked_add(1)
        {
            *count = next;
        } else {
            self.effects
                .push(Effect::Read(key, value, kind, std::num::NonZeroU32::MIN));
        }
        Some(())
    }

    fn assign(
        &mut self,
        base: &Bindings,
        key: u32,
        value: Version,
        global: bool,
        editable: Option<Box<DefinitionSite>>,
    ) {
        if global {
            if self.scopes.iter().any(|scope| scope.contains_key(&key)) {
                for scope in Arc::make_mut(&mut self.scopes) {
                    if scope.contains_key(&key) {
                        Arc::make_mut(scope).remove(&key);
                    }
                }
            }
        } else {
            let before = self.value(key, base);
            if self
                .scopes
                .last()
                .is_some_and(|scope| !scope.contains_key(&key))
            {
                let scope = Arc::make_mut(&mut self.scopes)
                    .last_mut()
                    .expect("active group");
                Arc::make_mut(scope).insert(key, before);
            }
        }
        self.writes.insert(key, Some(value));
        self.effects.push(Effect::Write(key, Some(value), editable));
    }

    fn leave(&mut self) -> Option<()> {
        let scope = Arc::make_mut(&mut self.scopes).pop()?;
        for (&key, &before) in scope.iter() {
            self.writes.insert(key, before);
            self.effects.push(Effect::Write(key, before, None));
        }
        Some(())
    }
}

type LoaderRead<'a> = (usize, &'a str, Option<&'a [String]>);

fn literal_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, '/' | '.' | '_' | '-'))
}

fn local_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|byte| byte.is_ascii_alphabetic())
        && !name.starts_with("if")
        && !crate::syntax::context_builtin_command(name)
        && !crate::syntax::project_export_reader(name)
        && !matches!(name, "verb" | "else" | "fi" | "unless" | "catcode")
}

impl Bindings {
    fn symbol(&mut self, name: &str) -> Option<u32> {
        if let Some(&key) = self.symbols.get(name) {
            return Some(key);
        }
        if self.symbols.len() >= 4096
            || !local_name(name)
            || self
                .inherited
                .as_ref()
                .is_some_and(|base| base.contains(name))
        {
            return None;
        }
        let key = u32::try_from(self.symbols.len()).ok()?;
        self.symbols.insert(name.to_owned(), key);
        self.values.push(None);
        Some(key)
    }

    fn replay(
        &mut self,
        effects: &[Effect],
        mut transition: impl FnMut(u32, &Effect, Option<Version>),
    ) -> Option<()> {
        let mut writes = BTreeMap::new();
        for (position, effect) in (0..u32::try_from(effects.len()).ok()?).zip(effects) {
            let key = match effect {
                Effect::Read(key, ..) | Effect::Write(key, _, _) => *key as usize,
            };
            if key >= 4096 {
                return None;
            }
            let incoming = writes
                .get(&key)
                .copied()
                .unwrap_or_else(|| self.values.get(key).copied().flatten());
            match effect {
                Effect::Read(_, expected, dependency, _) => {
                    if incoming != *expected || !dependency.accepts(incoming) {
                        return None;
                    }
                }
                Effect::Write(_, version, _) => {
                    writes.insert(key, *version);
                }
            }
            transition(position, effect, incoming);
        }
        if let Some(&last) = writes.keys().next_back()
            && last >= self.values.len()
        {
            self.values.resize(last + 1, None);
        }
        for (key, value) in writes {
            self.values[key] = value;
        }
        Some(())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Scope changes, temporary names and binding effects commit or roll back together."
    )]
    fn execute<'a>(
        &mut self,
        text: &'a str,
        loader: Option<LoaderRead<'_>>,
        root: bool,
        controls: Option<ControlTape<'a>>,
    ) -> (BlockBindings, Option<Blocks>, Option<Rejection>) {
        let mut delta = Delta {
            scopes: self.continuation.clone().unwrap_or_default(),
            writes: BTreeMap::new(),
            effects: Vec::new(),
        };
        let mut generation = self.generation;
        let initial = self.symbols.len();
        let mut isolated = loader.is_none() && delta.scopes.is_empty() && self.inherited.is_none();
        let mut gaps = Vec::new();
        let mut groups = Vec::new();
        let mut local_group = None;
        let mut temporary = Vec::<&'a str>::new();
        let mut rejection = None;
        let prefix = loader.map_or(text, |(at, _, _)| &text[..at]);
        let mut consume = |at: usize, operation: Operation<'a>| -> Option<()> {
            match operation {
                Operation::Text(gap) if prose(gap) => gaps.push(at..at + gap.len()),
                Operation::Text(gap) if gap.bytes().all(|byte| byte.is_ascii_whitespace()) => (),
                Operation::Document if root && delta.scopes.is_empty() => isolated = false,
                Operation::EnterScope => {
                    if delta.scopes.is_empty() && self.inherited.is_none() {
                        temporary.clear();
                        local_group = Some((at, gaps.len(), delta.effects.len()));
                    }
                    Arc::make_mut(&mut delta.scopes).push(Arc::default());
                }
                Operation::LeaveScope => {
                    delta.leave()?;
                    if delta.scopes.is_empty()
                        && let Some((open, gap, first)) = local_group.take()
                        && first < delta.effects.len()
                    {
                        while let Some(name) = temporary.pop() {
                            let key = self.symbols.remove(name)?;
                            if key as usize + 1 != self.values.len()
                                || delta.writes.remove(&key) != Some(None)
                            {
                                return None;
                            }
                            self.values.pop();
                        }
                        delta.effects.truncate(first);
                        gaps.truncate(gap);
                        groups.push(gap);
                        gaps.push(open..at + r"\endgroup".len());
                    }
                }
                Operation::Read(name) => {
                    local_group = None;
                    isolated = false;
                    let key = self.symbol(name)?;
                    delta.read(self, key, Dependency::Invocation)?;
                }
                event @ Operation::Define { .. } => {
                    let definition = Definition::execute(prefix, event)?;
                    let allocated = self.values.len();
                    let key = self.symbol(definition.name)?;
                    if local_group.is_some() && self.values.len() > allocated {
                        temporary.push(definition.name);
                    }
                    if definition.provide && delta.value(key, self).is_some() {
                        definition.interface?;
                        local_group = None;
                        isolated = false;
                        return delta.read(self, key, Dependency::Present);
                    }
                    if definition.conditional {
                        delta.read(self, key, Dependency::Presence)?;
                    }
                    generation = generation.checked_add(1)?;
                    let version = Version {
                        generation,
                        literal: definition.literal,
                        unary: definition.unary,
                    };
                    let editable = definition.site(!delta.scopes.is_empty());
                    if definition.conditional || !editable.as_ref().is_some_and(|site| site.scoped)
                    {
                        local_group = None;
                        isolated = false;
                    }
                    delta.assign(self, key, version, definition.global, editable);
                }
                _ => return None,
            }
            Some(())
        };
        let bindings = BlockBindings::execute(
            prefix,
            controls,
            Some(&mut |at, operation| {
                if consume(at, operation).is_none() {
                    rejection = Some(at);
                    return false;
                }
                true
            }),
        );
        let mut prefix_groups = None;
        let finish = || {
            if let Some(at) = rejection {
                if delta.scopes.is_empty() && !groups.is_empty() && !text.contains("^^") {
                    prefix_groups = Blocks::before_barrier(text, at, gaps, &groups);
                }
                return None;
            }
            if self.continuation.is_none() && !delta.scopes.is_empty() {
                return None;
            }
            if let Some((_, command, reads)) = loader {
                if !matches!(command, "input" | "include") {
                    return None;
                }
                for name in reads? {
                    let key = self.symbol(name)?;
                    delta.read(self, key, Dependency::Expansion)?;
                }
            }
            if isolated
                && delta.scopes.is_empty()
                && (!delta.writes.is_empty() || !groups.is_empty())
                && delta
                    .writes
                    .iter()
                    .all(|(&key, value)| self.values.get(key as usize) == Some(value))
            {
                return Some(Blocks {
                    isolated: true,
                    groups: Vec::new(),
                    digest: blake3::hash(text.as_bytes()).into(),
                    gaps: std::iter::once(0..text.len()).collect(),
                    effects: Vec::new(),
                    definitions: Vec::new(),
                });
            }
            let digest = Blocks::digest(text, &gaps)?;
            for (key, value) in delta.writes {
                self.values[key as usize] = value;
            }
            if let Some(scopes) = &mut self.continuation {
                *scopes = delta.scopes;
            }
            self.generation = generation;
            Some(Blocks {
                isolated: false,
                groups,
                digest,
                gaps,
                effects: delta.effects,
                definitions: Vec::new(),
            })
        };
        let result = finish();
        let rejected = result.is_none().then(|| Rejection {
            at: rejection.unwrap_or(prefix.len()),
            prefix_groups,
        });
        if result.as_ref().is_none_or(|blocks| blocks.isolated) && self.symbols.len() > initial {
            self.symbols.retain(|_, key| (*key as usize) < initial);
            self.values.truncate(initial);
        }
        (bindings, result, rejected)
    }
}

struct Rejection {
    at: usize,
    prefix_groups: Option<Box<Blocks>>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Interface {
    identity: [u8; 32],
    arity: u8,
}

struct DefinitionSite {
    span: Range<usize>,
    interface: Interface,
    scoped: bool,
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "Binding scope, presence checks and replacement properties are independent facts."
)]
struct Definition<'a> {
    name: &'a str,
    span: Range<usize>,
    conditional: bool,
    provide: bool,
    global: bool,
    literal: bool,
    unary: bool,
    value: &'a str,
    interface: Option<Interface>,
}

impl<'a> Definition<'a> {
    fn execute(source: &'a str, event: Operation<'a>) -> Option<Self> {
        let Operation::Define {
            name,
            command,
            span,
            body,
            conditional,
            global,
            arity,
        } = event
        else {
            return None;
        };
        let binding = source.get(span.clone())?;
        if binding.bytes().filter(|&byte| byte == b'\\').count() != 2
            || !binding.chars().all(|ch| {
                ch.is_alphanumeric()
                    || ch.is_ascii_whitespace()
                    || matches!(ch, '\\' | '{' | '}' | '[' | ']' | '#' | '.' | ',' | '-')
            })
        {
            return None;
        }
        let value = source.get(body.clone())?;
        let literal = arity == Some(0) && !binding.contains(['#', '[', ']']) && literal_name(value);
        let interface = arity.filter(|&count| count <= 9).and_then(|count| {
            if !matches!(
                command,
                "def" | "gdef" | "newcommand" | "renewcommand" | "providecommand"
            ) || body.end.checked_add(1)? != span.end
                || !Self::replacement(value, count)
            {
                return None;
            }
            let mut identity = blake3::Hasher::new();
            identity.update(command.as_bytes());
            identity.update(&[0]);
            identity.update(name.as_bytes());
            Some(Interface {
                identity: identity.finalize().into(),
                arity: u8::try_from(count).ok()?,
            })
        });
        let unary = command == "def" && arity == Some(1) && value == "#1" && interface.is_some();
        Some(Self {
            name,
            span,
            conditional,
            provide: command == "providecommand",
            global,
            literal,
            unary,
            value,
            interface,
        })
    }

    fn replacement(text: &str, arity: usize) -> bool {
        let mut bytes = text.bytes();
        while let Some(byte) = bytes.next() {
            match byte {
                b'#' => {
                    let Some(digit @ b'1'..=b'9') = bytes.next() else {
                        return false;
                    };
                    if usize::from(digit - b'0') > arity {
                        return false;
                    }
                }
                b'[' | b']' | b'\\' => return false,
                _ => (),
            }
        }
        !text.trim().is_empty()
    }

    fn site(&self, grouped: bool) -> Option<Box<DefinitionSite>> {
        Some(Box::new(DefinitionSite {
            span: self.span.clone(),
            interface: self.interface?,
            scoped: grouped && !self.global,
        }))
    }
}

impl Blocks {
    fn before_barrier(
        text: &str,
        at: usize,
        mut gaps: Vec<Range<usize>>,
        groups: &[usize],
    ) -> Option<Box<Self>> {
        if at >= text.len() {
            return None;
        }
        for (target, &index) in groups.iter().enumerate() {
            let group = gaps.get(index)?.clone();
            if group.end > at {
                return None;
            }
            gaps[target] = group;
        }
        gaps.truncate(groups.len());
        gaps.shrink_to_fit();
        Some(Box::new(Self {
            isolated: false,
            groups: (0..gaps.len()).collect(),
            digest: Self::digest(text, &gaps)?,
            gaps,
            effects: Vec::new(),
            definitions: Vec::new(),
        }))
    }

    fn guarded_prefix(&self, size: usize) -> bool {
        !self.isolated
            && self.effects.is_empty()
            && self.definitions.is_empty()
            && self.gaps.last().is_some_and(|gap| gap.end < size)
            && self.groups.iter().copied().eq(0..self.gaps.len())
    }

    fn digest(text: &str, gaps: &[Range<usize>]) -> Option<[u8; 32]> {
        let mut digest = blake3::Hasher::new();
        let mut cursor = 0;
        let tail = text.len()..text.len();
        for gap in gaps.iter().chain([&tail]) {
            let fixed = text.get(cursor..gap.start)?;
            digest.update(&fixed.len().to_le_bytes());
            digest.update(fixed.as_bytes());
            cursor = gap.end;
        }
        Some(digest.finalize().into())
    }

    fn local_group_end(text: &str, start: usize) -> Option<usize> {
        let ("begingroup", mut cursor) = crate::syntax::command_at(text, start)? else {
            return None;
        };
        let mut depth = 1usize;
        let mut defined = false;
        loop {
            let at = cursor + text.get(cursor..)?.find('\\')?;
            let gap = text.get(cursor..at)?;
            if !gap.trim_ascii().is_empty() && !prose(gap) {
                return None;
            }
            let (name, end) = crate::syntax::command_at(text, at)?;
            let control = crate::syntax::ProjectControl {
                start: at,
                name,
                end,
            };
            let (operation, finish) = control.binding_operation(text, None);
            match operation {
                Operation::EnterScope => depth += 1,
                Operation::LeaveScope => {
                    depth -= 1;
                    if depth == 0 {
                        return defined.then_some(finish);
                    }
                }
                event @ Operation::Define { .. } => {
                    let definition = Definition::execute(text, event)?;
                    if !local_name(definition.name)
                        || definition.global
                        || definition.conditional
                        || definition.interface.is_none()
                    {
                        return None;
                    }
                    defined = true;
                }
                _ => return None,
            }
            cursor = finish;
        }
    }

    fn reexecute_calls(&self, text: &str, edit: &mut Edit) -> Option<()> {
        let mut replay = None;
        for change in &mut edit.changes {
            let slot = self.definitions.get(change.position)?;
            if !slot.scoped
                || slot.until.part != slot.writer.part
                || slot.readers.is_empty()
                || !(change.unary || change.literal)
            {
                continue;
            }
            let writer = slot.writer.event as usize;
            let Effect::Write(_, Some(version), _) = self.effects.get(writer)? else {
                return None;
            };
            if !change.shape_changed(*version, slot)
                || !slot.readers.iter().any(|at| {
                    matches!(
                        self.effects.get(at.event as usize),
                        Some(Effect::Read(_, _, Dependency::Invocation, _))
                    )
                })
            {
                continue;
            }
            if replay.is_none() {
                let mut entry = Bindings::default();
                let (_, executed, _) = entry.execute(text, None, false, None);
                if entry.values.iter().any(Option::is_some) {
                    return None;
                }
                replay = Some(executed?);
            }
            let effects = &replay.as_ref()?.effects;
            if effects.len() != self.effects.len() {
                return None;
            }
            let Effect::Write(symbol, Some(actual), Some(site)) = effects.get(writer)? else {
                return None;
            };
            if !site.scoped
                || site.span != *edit.gaps.as_ref()?.get(slot.gap)?
                || actual.literal != change.literal
                || actual.unary != change.unary
                || !matches!(effects.get(slot.until.event as usize)?, Effect::Write(key, replacement, _) if key == symbol && *replacement != Some(*actual))
            {
                return None;
            }
            for at in &slot.readers {
                let index = at.event as usize;
                let Effect::Read(_, _, dependency, count) = self.effects.get(index)? else {
                    return None;
                };
                if at.part != slot.writer.part
                    || !matches!(effects.get(index)?,
                    Effect::Read(key, Some(value), kind, seen) if key == symbol && value == actual && kind == dependency && seen == count)
                {
                    return None;
                }
            }
            change.replayed = true;
        }
        Some(())
    }

    fn rebase(
        &self,
        old_len: usize,
        input: &mut EditInput<'_>,
        offset: usize,
        terminal: bool,
    ) -> Option<Rebased> {
        let text = input.text.get(offset..)?;
        if self.isolated {
            if !terminal
                || !matches!(self.gaps.as_slice(), [gap] if *gap == (0..old_len))
                || !self.effects.is_empty()
                || !self.definitions.is_empty()
            {
                return None;
            }
            if input.isolated != Some(offset)
                && self.digest != input.digest(offset..input.text.len())?
            {
                let (_, summary, _) = Bindings::default().execute(text, None, false, None);
                if !summary?.isolated {
                    return None;
                }
                input.isolated = Some(offset);
            }
            return Some(Rebased {
                gaps: std::iter::once(0..text.len()).collect(),
                size: text.len(),
                changes: Vec::new(),
            });
        }
        let mut gaps = Vec::with_capacity(self.gaps.len());
        let mut changes = Vec::new();
        let mut definitions = self.definitions.iter().enumerate().peekable();
        let mut groups = self.groups.iter().copied().peekable();
        let mut before = 0;
        let mut after = 0usize;
        for (index, gap) in self.gaps.iter().enumerate() {
            if gap.is_empty() || gap.end > old_len {
                return None;
            }
            let start = after.checked_add(gap.start.checked_sub(before)?)?;
            if groups.next_if_eq(&index).is_some() {
                after = input
                    .group_end(offset.checked_add(start)?)?
                    .checked_sub(offset)?;
            } else if let Some((position, slot)) =
                definitions.next_if(|(_, slot)| slot.gap == index)
            {
                let absolute = offset.checked_add(start)?;
                let old_end = absolute.checked_add(gap.len())?;
                if input.digest(absolute..old_end) == Some(slot.digest) {
                    after = old_end - offset;
                } else {
                    let definition = input.declaration(absolute)?;
                    if definition.interface.identity != slot.interface.identity
                        || slot.expansion.as_deref().is_some_and(|prior| {
                            !definition.literal
                                || prior
                                    != blake3::hash(
                                        &input.text.as_bytes()
                                            [definition.body_start..definition.end - 1],
                                    )
                                    .as_bytes()
                        })
                    {
                        return None;
                    }
                    after = definition.end.checked_sub(offset)?;
                    changes.push(Change {
                        position,
                        digest: definition.digest,
                        arity: definition.interface.arity,
                        literal: definition.literal,
                        unary: definition.unary,
                        replayed: false,
                        readers: 0,
                        version_updates: Vec::new(),
                    });
                }
            } else {
                let prefix = text.get(..start)?;
                if (prefix.ends_with(r"\begingroup") || prefix.ends_with(r"\endgroup"))
                    && crate::syntax::command_at(text, prefix.rfind('\\')?)?.1 != start
                {
                    return None;
                }
                after = input
                    .prose_end(offset.checked_add(start)?, gap.end == old_len && terminal)?
                    - offset;
            }
            gaps.push(start..after);
            before = gap.end;
        }
        let size = after.checked_add(old_len.checked_sub(before)?)?;
        if groups.next().is_some()
            || definitions.next().is_some()
            || self.digest != Self::digest(text.get(..size)?, &gaps)?
        {
            return None;
        }
        Some(Rebased {
            gaps,
            size,
            changes,
        })
    }
}

struct Rebased {
    gaps: Vec<Range<usize>>,
    size: usize,
    changes: Vec<Change>,
}

#[derive(Clone, Copy)]
struct EditedDeclaration {
    interface: Interface,
    end: usize,
    literal: bool,
    unary: bool,
    body_start: usize,
    digest: [u8; 32],
}

struct EditInput<'a> {
    text: &'a str,
    repeated: bool,
    isolated: Option<usize>,
    declarations: BTreeMap<usize, EditedDeclaration>,
    groups: BTreeMap<usize, usize>,
    prose: BTreeMap<usize, usize>,
    digests: BTreeMap<(usize, usize), [u8; 32]>,
}

impl<'a> EditInput<'a> {
    const MAX_FACTS: usize = 4096;

    const fn new(text: &'a str, repeated: bool) -> Self {
        Self {
            text,
            repeated,
            isolated: None,
            declarations: BTreeMap::new(),
            groups: BTreeMap::new(),
            prose: BTreeMap::new(),
            digests: BTreeMap::new(),
        }
    }

    fn can_store(&self) -> bool {
        self.repeated
            && self.declarations.len() + self.groups.len() + self.prose.len() + self.digests.len()
                < Self::MAX_FACTS
    }

    fn digest(&mut self, range: Range<usize>) -> Option<[u8; 32]> {
        let key = (range.start, range.end);
        if let Some(&digest) = self.digests.get(&key) {
            return Some(digest);
        }
        let digest = blake3::hash(self.text.get(range)?.as_bytes()).into();
        if self.can_store() {
            self.digests.insert(key, digest);
        }
        Some(digest)
    }

    fn prose_end(&mut self, start: usize, terminal: bool) -> Option<usize> {
        if let Some(&end) = self.prose.get(&start) {
            return (terminal == (end == self.text.len())).then_some(end);
        }
        let end = if terminal {
            self.text.len()
        } else {
            start + self.text.get(start..)?.find('\\')?
        };
        if !prose(self.text.get(start..end)?) {
            return None;
        }
        if self.can_store() {
            self.prose.insert(start, end);
        }
        Some(end)
    }

    fn group_end(&mut self, start: usize) -> Option<usize> {
        if let Some(&end) = self.groups.get(&start) {
            return Some(end);
        }
        let end = Blocks::local_group_end(self.text, start)?;
        if self.can_store() {
            self.groups.insert(start, end);
        }
        Some(end)
    }

    fn declaration(&mut self, start: usize) -> Option<EditedDeclaration> {
        if let Some(&cached) = self.declarations.get(&start) {
            return Some(cached);
        }
        let event = crate::syntax::ProjectControl::declaration_at(self.text, start)?;
        let definition = Definition::execute(self.text, event)?;
        if definition.span.start != start {
            return None;
        }
        let parsed = EditedDeclaration {
            interface: definition.interface?,
            end: definition.span.end,
            literal: definition.literal,
            unary: definition.unary,
            body_start: definition.span.end - 1 - definition.value.len(),
            digest: self.digest(definition.span)?,
        };
        if self.can_store() {
            self.declarations.insert(start, parsed);
        }
        Some(parsed)
    }
}

impl Replay {
    pub(in super::super) fn stopped_leaf(
        &mut self,
        path: &Path,
        start: usize,
        len: usize,
        at: usize,
    ) {
        let Some(layout) = &mut self.layout else {
            return;
        };
        let Some(&file) = self.order.get(path) else {
            self.disable_segments();
            return;
        };
        let index = layout.parts.len();
        if layout.frontier.recording() {
            layout.frontier = Frontier::Blocked {
                first: layout.frontier.first_uncommitted().unwrap_or(index),
                at: start,
            };
            self.bindings = Bindings {
                generation: self.bindings.generation,
                ..Default::default()
            };
        }
        layout.frozen.insert(index, FrozenPart::EndInput(at));
        layout.parts.push(Part {
            file,
            start,
            bytes: 0..len,
            passive: false,
            terminal: true,
            blocks: None,
        });
    }

    pub(in super::super) fn disable_segments(&mut self) {
        self.layout = None;
        self.bindings = Bindings::default();
    }

    pub(in super::super) fn enable_segments(&mut self, config: &crate::Config) {
        if config.project.encoding.is_none()
            && config.project.encodings.is_empty()
            && config.project.engine == crate::config::EngineProfile::Auto
            && config.syntax == crate::config::SyntaxConfig::default()
            && config.protect == crate::config::ProtectConfig::default()
        {
            self.layout = Some(Layout::default());
            self.bindings = Bindings {
                continuation: Some(Arc::default()),
                ..Bindings::default()
            };
        }
    }

    pub(in super::super) fn recording(&self) -> bool {
        self.layout
            .as_ref()
            .is_some_and(|layout| layout.frontier.recording())
    }

    pub(in super::super) fn blocked(&self) -> bool {
        self.layout
            .as_ref()
            .is_some_and(|layout| matches!(layout.frontier, Frontier::Blocked { .. }))
    }

    pub(in super::super) fn resume_at(
        &mut self,
        end: usize,
        options: &Arc<crate::Config>,
        exports: &Arc<DeclarationSnapshot>,
        targets: &std::collections::HashSet<String>,
    ) -> Option<usize> {
        let layout = self.layout.as_mut()?;
        let Frontier::Blocked { first, at } = layout.frontier else {
            return None;
        };
        let last = layout.parts.last()?;
        let boundary = last.start.checked_add(last.bytes.len())?;
        if end < boundary || end - boundary > 3 || at >= end {
            return None;
        }
        let inherited = Inherited {
            options: Arc::clone(options),
            exports: Arc::clone(exports),
        };
        if [
            "def",
            "gdef",
            "edef",
            "xdef",
            "input",
            "include",
            "newcommand",
            "renewcommand",
            "providecommand",
            "begingroup",
            "endgroup",
            "begin",
            "end",
            "documentclass",
        ]
        .iter()
        .any(|&name| targets.contains(name) || inherited.contains(name))
        {
            return None;
        }
        layout.discard_from(first)?;
        layout.restarts.push(layout.parts.len());
        layout.frontier = Frontier::Ready;
        self.bindings.inherited = Some(inherited);
        self.bindings.continuation = Some(Arc::default());
        Some(at)
    }

    pub(in super::super) fn segment<'a>(
        &mut self,
        path: &Path,
        start: usize,
        source: &'a str,
        bytes: Range<usize>,
        loader: Option<LoaderRead<'_>>,
        controls: Option<ControlTape<'a>>,
    ) -> Option<BlockBindings> {
        let layout = self.layout.as_mut()?;
        let &file = self.order.get(path)?;
        let text = &source[bytes.clone()];
        if bytes.is_empty() {
            return None;
        }
        let terminal = bytes.end == source.len();
        let mut recorded = None;
        let mut blocks = None;
        let mut rejection = None;
        let recording = layout.frontier.recording();
        let plain = recording && terminal && bytes.start == 0 && prose(text);
        if plain {
            recorded = Some(BlockBindings::Reads(Vec::new()));
        } else if recording {
            let (bindings, summary, rejected) = self.bindings.execute(
                text,
                loader.map(|(at, command, reads)| (at - bytes.start, command, reads)),
                file == 0,
                controls,
            );
            recorded = Some(bindings);
            blocks = summary.map(Box::new);
            rejection = rejected;
        }
        let passive = plain || blocks.is_some();
        if recording {
            let first = layout
                .frontier
                .first_uncommitted()
                .unwrap_or(layout.parts.len());
            layout.frontier = if !passive {
                let rejected = rejection?;
                let at = start.saturating_add(rejected.at);
                if first == layout.parts.len() {
                    blocks = rejected.prefix_groups;
                }
                self.bindings = Bindings {
                    generation: self.bindings.generation,
                    ..Default::default()
                };
                Frontier::Blocked { first, at }
            } else if self
                .bindings
                .continuation
                .as_ref()
                .is_some_and(|scopes| !scopes.is_empty())
            {
                Frontier::Open(first)
            } else {
                Frontier::Ready
            };
        }
        layout.parts.push(Part {
            file,
            start,
            bytes,
            passive,
            terminal,
            blocks,
        });
        recorded
    }
}

#[derive(Default)]
struct Lifetime {
    until: Option<Location>,
    readers: Vec<Location>,
    observations: usize,
    expansion: bool,
}

pub(super) struct FileEntries<'a> {
    layout: &'a Layout,
    offsets: Vec<usize>,
    indices: Vec<usize>,
}

pub(super) struct EditBatch<'a> {
    entries: FileEntries<'a>,
    pending: Option<Vec<(usize, Edit)>>,
}

impl EditBatch<'_> {
    pub(super) fn stage(&mut self, file: usize, bytes: &[u8]) -> Option<()> {
        let mut pending = self.pending.take()?;
        let first = pending.len();
        self.entries
            .layout
            .rebase_file(self.entries.get(file)?, bytes, &mut pending)?;
        for (index, edit) in &mut pending[first..] {
            if edit.changes.is_empty() {
                continue;
            }
            let part = self.entries.layout.parts.get(*index)?;
            if part.terminal && edit.bytes.start == 0 {
                let text = std::str::from_utf8(bytes.get(edit.bytes.clone())?).ok()?;
                part.blocks.as_ref()?.reexecute_calls(text, edit)?;
            }
        }
        self.pending = Some(pending);
        Some(())
    }

    pub(super) fn finish(self) -> Option<BTreeMap<usize, Edit>> {
        self.entries.layout.resolve_edits(self.pending?)
    }
}

impl FileEntries<'_> {
    pub(super) fn get(&self, file: usize) -> Option<&[usize]> {
        let from = *self.offsets.get(file)?;
        let to = *self.offsets.get(file + 1)?;
        let indices = self.indices.get(from..to)?;
        let committed = self
            .layout
            .frontier
            .first_uncommitted()
            .unwrap_or(self.layout.parts.len());
        if *indices.last()? >= committed {
            return None;
        }
        let mut expected = 0;
        let mut length = None;
        for &index in indices {
            let part = &self.layout.parts[index];
            if part.bytes.start != expected
                || part.bytes.is_empty()
                || !part.passive
                    && part.blocks.is_none()
                    && !matches!(self.layout.frozen.get(&index), Some(FrozenPart::Digest(_)))
            {
                return None;
            }
            expected = part.bytes.end;
            if part.terminal {
                if *length.get_or_insert(expected) != expected {
                    return None;
                }
                expected = 0;
            }
        }
        (expected == 0).then_some(indices)
    }
}

impl Layout {
    fn discard_from(&mut self, first: usize) -> Option<()> {
        for part in self.parts.get_mut(first..)? {
            if part.passive {
                part.blocks = None;
            }
            part.passive = false;
        }
        Some(())
    }

    fn separators(&self) -> Option<(usize, usize)> {
        if self.restarts.windows(2).any(|pair| pair[0] >= pair[1])
            || self
                .restarts
                .iter()
                .any(|&next| next == 0 || next > self.parts.len() || self.parts[next - 1].passive)
        {
            return None;
        }
        if self.parts.is_empty() {
            return None;
        }
        let mut end = 0;
        let mut count = 0usize;
        if self.frozen.keys().any(|&index| {
            self.parts
                .get(index)
                .is_none_or(|part| part.passive || part.blocks.is_some())
        }) {
            return None;
        }
        for (index, part) in self.parts.iter().enumerate() {
            if part.passive
                && index > 0
                && !self.parts[index - 1].passive
                && self.restarts.binary_search(&index).is_err()
            {
                return None;
            }
            if part.bytes.is_empty()
                || part.passive
                    && part.blocks.is_none()
                    && (!part.terminal || part.bytes.start != 0)
                || !part.passive
                    && part
                        .blocks
                        .as_ref()
                        .is_some_and(|blocks| !blocks.guarded_prefix(part.bytes.len()))
            {
                return None;
            }
            count = count.checked_add(part.start.checked_sub(end)?)?;
            end = part.start.checked_add(part.bytes.len())?;
        }
        let tail = self.end.checked_sub(end)?;
        count = count.checked_add(tail)?;
        let limit = self.parts.len().checked_mul(3)?.checked_add(1)?;
        (count <= limit).then_some((count, tail))
    }

    fn close_dependencies(&mut self, tape: &super::super::SourceTape) -> Option<()> {
        let mut start = 0;
        while start < self.parts.len() {
            if !self.parts[start].passive {
                start += 1;
                continue;
            }
            let span = self.parts[start..]
                .iter()
                .take_while(|part| part.passive)
                .count();
            Self::close_domain(&mut self.parts[start..start + span], start, tape)?;
            start += span;
        }
        Some(())
    }

    fn binding_lifetimes(parts: &[Part], start: usize) -> Option<BTreeMap<u32, Lifetime>> {
        let mut state = Bindings::default();
        let mut links = BTreeMap::<u32, Lifetime>::new();
        for (offset, part) in parts.iter().enumerate() {
            let index = start + offset;
            let Some(blocks) = &part.blocks else {
                continue;
            };
            let part = u32::try_from(index).ok()?;
            state.replay(&blocks.effects, |event, effect, incoming| {
                let location = Location { part, event };
                match effect {
                    Effect::Read(_, Some(version), dependency, count) => {
                        if let Some(link) = links.get_mut(&version.generation) {
                            link.expansion |= *dependency == Dependency::Expansion;
                            if let Some(total) = link.observations.checked_add(count.get() as usize)
                            {
                                link.observations = total;
                                link.readers.push(location);
                            } else {
                                links.remove(&version.generation);
                            }
                        }
                    }
                    Effect::Read(_, None, ..) => (),
                    Effect::Write(_, value, site) => {
                        if let Some(link) =
                            incoming.and_then(|prior| links.get_mut(&prior.generation))
                        {
                            link.until = Some(location);
                        }
                        if let Some(version) = value {
                            if site.is_some() {
                                links.entry(version.generation).or_default();
                            }
                            if let Some(link) = links.get_mut(&version.generation) {
                                link.until = None;
                            }
                        }
                    }
                }
            })?;
        }
        Some(links)
    }

    fn close_domain(
        parts: &mut [Part],
        start: usize,
        tape: &super::super::SourceTape,
    ) -> Option<()> {
        let mut links = Self::binding_lifetimes(parts, start)?;
        for (offset, part) in parts.iter_mut().enumerate() {
            let index = start + offset;
            let Some(blocks) = &mut part.blocks else {
                continue;
            };
            let mut mutable = Vec::new();
            for (event, effect) in blocks.effects.iter_mut().enumerate() {
                if let Effect::Write(_, Some(version), body) = effect
                    && let Some(site) = body.take()
                    && let Some(Lifetime {
                        until: Some(until),
                        readers,
                        observations,
                        expansion,
                    }) = links.remove(&version.generation)
                {
                    let writer = Location {
                        part: u32::try_from(index).ok()?,
                        event: u32::try_from(event).ok()?,
                    };
                    mutable.push((*site, writer, until, readers, observations, expansion));
                }
            }
            if mutable.is_empty() {
                continue;
            }
            let text = tape.slice(part.start..part.start.checked_add(part.bytes.len())?)?;
            let mut gaps = Vec::with_capacity(blocks.gaps.len() + mutable.len());
            let mut prose = std::mem::take(&mut blocks.gaps).into_iter().peekable();
            let mut groups = blocks.groups.iter_mut().peekable();
            for (site, writer, until, readers, observations, expansion) in mutable {
                let body = site.span;
                let expansion = if expansion {
                    let control = crate::syntax::ProjectControl::declaration_at(&text, body.start)?;
                    let definition = Definition::execute(&text, control)?;
                    if !definition.literal || definition.span != body {
                        return None;
                    }
                    Some(Box::new(blake3::hash(definition.value.as_bytes()).into()))
                } else {
                    None
                };
                while let Some(gap) = prose.next_if(|gap| gap.end <= body.start) {
                    gaps.push(gap);
                }
                let inserted = blocks.definitions.len();
                let consumed = gaps.len().checked_sub(inserted)?;
                while let Some(group) = groups.next_if(|index| **index < consumed) {
                    *group += inserted;
                }
                blocks.definitions.push(DefinitionSlot {
                    gap: gaps.len(),
                    writer,
                    interface: site.interface,
                    scoped: site.scoped,
                    digest: blake3::hash(text.get(body.clone())?.as_bytes()).into(),
                    until,
                    readers: readers.into_boxed_slice(),
                    expansion,
                    observations,
                });
                gaps.push(body);
            }
            for group in groups {
                *group += blocks.definitions.len();
            }
            gaps.extend(prose);
            blocks.gaps = gaps;
            blocks.digest = Blocks::digest(&text, &blocks.gaps)?;
        }
        Some(())
    }

    pub(super) fn seal(
        mut self,
        reads: &[FileRead],
        sources: &Sources,
        tape: &super::super::SourceTape,
    ) -> Option<Self> {
        if sources.buffer.get().is_some() || sources.explicit.is_some() {
            return None;
        }
        self.end = tape.len();
        if let Some(first) = self.frontier.first_uncommitted() {
            if sources.trace {
                let (reason, at) = match self.frontier {
                    Frontier::Open(_) => ("open-scope", self.end),
                    Frontier::Blocked { at, .. } => ("unproven-operation", at),
                    Frontier::Ready => return None,
                };
                eprintln!(
                    "trace: project-segment-rejection: first={first}, at={at}, reason={reason}"
                );
            }
            self.discard_from(first)?;
        }
        self.separators()?;
        self.close_dependencies(tape)?;
        let mut editable = vec![false; reads.len()];
        for part in &self.parts {
            *editable.get_mut(part.file)? |= part.passive || part.blocks.is_some();
        }
        let mut end = 0;
        for (index, part) in self.parts.iter().enumerate() {
            let path = &reads.get(part.file)?.path;
            if !tape
                .slice(end..part.start)?
                .bytes()
                .all(|byte| byte == b'\n')
            {
                return None;
            }
            end = part.start.checked_add(part.bytes.len())?;
            if !sources
                .with_bytes(path, |bytes| {
                    (part.terminal == (bytes.len() == part.bytes.end))
                        && bytes.get(part.bytes.clone()).is_some_and(|expected| {
                            if let Some(FrozenPart::EndInput(at)) = self.frozen.get(&index) {
                                return stopped_text(expected, *at).is_some_and(|text| {
                                    tape.matches_at(part.start, text.as_bytes())
                                });
                            }
                            if !part.passive && part.blocks.is_none() && editable[part.file] {
                                self.frozen.insert(index, blake3::hash(expected).into());
                            }
                            tape.matches_at(part.start, expected)
                        })
                })
                .ok()?
            {
                return None;
            }
        }
        if !tape
            .slice(end..tape.len())?
            .bytes()
            .all(|byte| byte == b'\n')
        {
            return None;
        }
        Some(self)
    }

    pub(super) fn batch(&self, files: usize) -> EditBatch<'_> {
        EditBatch {
            entries: self.entries(files),
            pending: Some(Vec::new()),
        }
    }

    pub(super) fn entries(&self, files: usize) -> FileEntries<'_> {
        let mut offsets = vec![0usize; files + 1];
        for part in &self.parts {
            if part.file >= files {
                return FileEntries {
                    layout: self,
                    offsets: Vec::new(),
                    indices: Vec::new(),
                };
            }
            offsets[part.file] += 1;
        }
        let mut total = 0;
        for offset in &mut offsets {
            total += *offset;
            *offset = total;
        }
        let mut indices = vec![0; total];
        for (index, part) in self.parts.iter().enumerate().rev() {
            offsets[part.file] -= 1;
            indices[offsets[part.file]] = index;
        }
        FileEntries {
            layout: self,
            offsets,
            indices,
        }
    }

    fn effect(&self, at: Location) -> Option<&Effect> {
        self.parts
            .get(at.part as usize)?
            .blocks
            .as_ref()?
            .effects
            .get(at.event as usize)
    }

    fn propagate(
        &self,
        part: usize,
        slot: &DefinitionSlot,
        change: &Change,
        shapes: &mut ShapeUpdates,
        owner: ChangeOwner,
    ) -> Option<usize> {
        if slot.writer.part as usize != part || slot.writer >= slot.until {
            return None;
        }
        let next = self.restarts.partition_point(|&cut| cut <= part);
        if self
            .restarts
            .get(next)
            .is_some_and(|&cut| cut <= slot.until.part as usize)
        {
            return None;
        }
        let Effect::Write(symbol, Some(version), _) = self.effect(slot.writer)? else {
            return None;
        };
        if !matches!(self.effect(slot.until)?, Effect::Write(key, next, _) if key == symbol && *next != Some(*version))
        {
            return None;
        }
        let shape_changed = change.shape_changed(*version, slot);
        if shape_changed {
            if !slot.scoped {
                return None;
            }
            shapes.register(slot, *symbol, *version, owner)?;
        }
        let mut previous = slot.writer;
        let mut reads = 0usize;
        for &at in &slot.readers {
            if at <= previous || at >= slot.until {
                return None;
            }
            let Effect::Read(key, Some(incoming), dependency, count) = self.effect(at)? else {
                return None;
            };
            if key != symbol || incoming != version || !dependency.accepts(Some(*incoming)) {
                return None;
            }
            match dependency {
                Dependency::Present => {}
                Dependency::Invocation
                    if (change.literal || change.unary) && (!shape_changed || change.replayed) => {}
                Dependency::Expansion
                    if !shape_changed && change.literal && slot.expansion.is_some() => {}
                _ => return None,
            }
            reads = reads.checked_add(count.get() as usize)?;
            previous = at;
        }
        (reads == slot.observations).then_some(reads)
    }

    fn rebase_file(
        &self,
        indices: &[usize],
        bytes: &[u8],
        pending: &mut Vec<(usize, Edit)>,
    ) -> Option<()> {
        let text = std::str::from_utf8(bytes).ok()?;
        let file = self.parts.get(*indices.first()?)?.file;
        let mut input = EditInput::new(
            text,
            indices.iter().skip(1).any(|&index| {
                self.parts
                    .get(index)
                    .is_some_and(|part| part.bytes.start == 0)
            }),
        );
        pending.reserve(indices.len());
        let mut last = None;
        let mut offset = 0usize;
        for &index in indices {
            let part = self.parts.get(index)?;
            if part.file != file
                || last
                    .replace(index)
                    .is_some_and(|previous| previous >= index)
            {
                return None;
            }
            let rest = text.get(offset..)?;
            let (gaps, size, changes) = if !part.passive && part.blocks.is_none() {
                let end = offset.checked_add(part.bytes.len())?;
                let FrozenPart::Digest(expected) = self.frozen.get(&index)? else {
                    return None;
                };
                if *expected != input.digest(offset..end)? {
                    return None;
                }
                (None, part.bytes.len(), Vec::new())
            } else if let Some(blocks) = &part.blocks {
                if !part.passive && !blocks.guarded_prefix(part.bytes.len()) {
                    return None;
                }
                let Rebased {
                    gaps,
                    size,
                    changes,
                } = blocks.rebase(part.bytes.len(), &mut input, offset, part.terminal)?;
                (Some(gaps), size, changes)
            } else {
                input.prose_end(offset, true)?;
                (None, rest.len(), Vec::new())
            };
            let end = offset.checked_add(size)?;
            if part.terminal != (end == text.len())
                || (part.bytes.len() >= super::super::LARGE_PROJECT_PREFIX)
                    != (size >= super::super::LARGE_PROJECT_PREFIX)
            {
                return None;
            }
            pending.push((
                index,
                Edit {
                    bytes: offset..end,
                    gaps,
                    changes,
                },
            ));
            offset = if part.terminal { 0 } else { end };
        }
        (offset == 0).then_some(())
    }

    fn resolve_edits(&self, mut pending: Vec<(usize, Edit)>) -> Option<BTreeMap<usize, Edit>> {
        if !pending.is_sorted_by_key(|entry| entry.0) {
            pending.sort_unstable_by_key(|entry| entry.0);
        }
        let mut shapes = ShapeUpdates::default();
        let mut previous = None;
        for edit in 0..pending.len() {
            let index = pending[edit].0;
            if previous.replace(index) == Some(index) {
                return None;
            }
            if pending[edit].1.changes.is_empty() {
                continue;
            }
            if shapes
                .spans
                .last()
                .is_some_and(|span| (span.end.part as usize) < index)
            {
                std::mem::take(&mut shapes).resolve(&self.parts, &mut pending[..edit])?;
            }
            let blocks = self.parts.get(index)?.blocks.as_ref()?;
            for (position, change) in pending[edit].1.changes.iter_mut().enumerate() {
                let slot = blocks.definitions.get(change.position)?;
                let owner = ChangeOwner { edit, position };
                change.readers = self.propagate(index, slot, change, &mut shapes, owner)?;
            }
        }
        shapes.resolve(&self.parts, &mut pending)?;
        Some(pending.into_iter().collect())
    }
}

struct Change {
    position: usize,
    literal: bool,
    unary: bool,
    replayed: bool,
    arity: u8,
    digest: [u8; 32],
    readers: usize,
    version_updates: Vec<Location>,
}

impl Change {
    const fn shape_changed(&self, version: Version, slot: &DefinitionSlot) -> bool {
        self.literal != version.literal
            || self.unary != version.unary
            || self.arity != slot.interface.arity
    }

    const fn update(&self, version: &mut Version) {
        version.literal = self.literal;
        version.unary = self.unary;
    }
}

struct ChangeOwner {
    edit: usize,
    position: usize,
}

struct ShapeUpdate {
    owner: ChangeOwner,
    unseen: usize,
    symbol: u32,
    version: Version,
    range: Range<Location>,
}

#[derive(Default)]
struct ShapeUpdates {
    generations: BTreeMap<u32, ShapeUpdate>,
    spans: Vec<Range<Location>>,
}

impl ShapeUpdates {
    fn register(
        &mut self,
        slot: &DefinitionSlot,
        symbol: u32,
        version: Version,
        owner: ChangeOwner,
    ) -> Option<()> {
        let range = slot.writer..slot.until;
        let update = ShapeUpdate {
            owner,
            unseen: slot.observations,
            symbol,
            version,
            range: range.clone(),
        };
        if self
            .generations
            .insert(version.generation, update)
            .is_some()
        {
            return None;
        }
        if let Some(previous) = self.spans.last_mut()
            && previous.end >= range.start
        {
            if previous.start > range.start {
                return None;
            }
            previous.end = previous.end.max(range.end);
        } else {
            self.spans.push(range);
        }
        Some(())
    }

    fn resolve(mut self, parts: &[Part], pending: &mut [(usize, Edit)]) -> Option<()> {
        for span in self.spans {
            for part in span.start.part..=span.end.part {
                let segment = parts.get(part as usize)?;
                if !segment.passive {
                    return None;
                }
                let Some(blocks) = &segment.blocks else {
                    if part == span.start.part || part == span.end.part {
                        return None;
                    }
                    continue;
                };
                let start = if part == span.start.part {
                    span.start.event
                } else {
                    0
                };
                let end = if part == span.end.part {
                    span.end.event
                } else {
                    u32::try_from(blocks.effects.len()).ok()?
                };
                let window = blocks.effects.get(start as usize..end as usize)?;
                for (event, effect) in (start..end).zip(window) {
                    let (Effect::Read(key, Some(version), ..)
                    | Effect::Write(key, Some(version), _)) = effect
                    else {
                        continue;
                    };
                    let Some(update) = self.generations.get_mut(&version.generation) else {
                        continue;
                    };
                    let at = Location { part, event };
                    if *key != update.symbol
                        || *version != update.version
                        || !update.range.contains(&at)
                    {
                        return None;
                    }
                    if at == update.range.start {
                        continue;
                    }
                    let (writer, edit) = pending.get_mut(update.owner.edit)?;
                    if *writer != update.range.start.part as usize {
                        return None;
                    }
                    let change = edit.changes.get_mut(update.owner.position)?;
                    if let Effect::Read(_, _, dependency, count) = effect {
                        if *dependency != Dependency::Present
                            && !(*dependency == Dependency::Invocation && change.replayed)
                        {
                            return None;
                        }
                        update.unseen = update.unseen.checked_sub(count.get() as usize)?;
                    }
                    if change.literal != version.literal || change.unary != version.unary {
                        change.version_updates.push(at);
                    }
                }
            }
        }
        self.generations
            .values()
            .all(|update| update.unseen == 0)
            .then_some(())
    }
}

pub(super) struct Edit {
    changes: Vec<Change>,
    bytes: Range<usize>,
    gaps: Option<Vec<Range<usize>>>,
}

impl Edit {
    fn shifts(
        &self,
        part: &Part,
        old_start: usize,
        start: usize,
        shifts: &mut Vec<(usize, usize, usize)>,
    ) -> Option<()> {
        if !part.passive && part.blocks.is_none() {
            return (part.bytes.len() == self.bytes.len()).then_some(());
        }
        let Some(new) = &self.gaps else {
            shifts.push((
                old_start,
                old_start.checked_add(part.bytes.len())?,
                start.checked_add(self.bytes.len())?,
            ));
            return Some(());
        };
        let old = part.blocks.as_ref()?;
        for (before, after) in old.gaps.iter().zip(new) {
            shifts.push((
                old_start.checked_add(before.start)?,
                old_start.checked_add(before.end)?,
                start.checked_add(after.end)?,
            ));
        }
        Some(())
    }
}

pub(super) struct Refresh {
    pub(super) manifest: Manifest,
    pub(super) edits: BTreeMap<usize, Edit>,
}

fn remap_graph(
    graph: &mut PreparedGraph,
    shifts: &[(usize, usize, usize)],
    old_end: usize,
) -> Option<()> {
    let remap = |offset: usize| remap(shifts, old_end, offset);
    for file in graph.files.values_mut() {
        file.end = remap(file.end)?;
    }
    if let Some(end) = &mut graph.preamble_end {
        *end = remap(*end)?;
    }
    let mut skipped = 0;
    for cut in &mut graph.source.compacted {
        cut.source = remap(cut.source.start)?..remap(cut.source.end)?;
        skipped = usize::checked_add(skipped, cut.source.len().checked_sub(1)?)?;
        cut.inference_end = cut.source.end.checked_sub(skipped)?;
    }
    Some(())
}

fn remap(shifts: &[(usize, usize, usize)], old_end: usize, offset: usize) -> Option<usize> {
    let count = shifts.partition_point(|&(_, end, _)| end <= offset);
    if offset > old_end
        || shifts
            .get(count)
            .is_some_and(|&(start, _, _)| start < offset)
    {
        return None;
    }
    shifts[..count]
        .last()
        .map_or(Some(offset), |&(_, old, new)| new.checked_add(offset - old))
}

impl Refresh {
    fn remap_edits(
        &self,
        mut apply: impl FnMut(&Path, &[(usize, usize, usize)], usize) -> Option<()>,
    ) -> Option<()> {
        let layout = self.manifest.layout.as_ref()?;
        let mut pending = BTreeMap::new();
        for (&index, edit) in &self.edits {
            let part = layout.parts.get(index)?;
            let (shifts, end, complete) = pending
                .entry(part.file)
                .or_insert_with(|| (Vec::new(), 0, false));
            if *complete {
                continue;
            }
            if *end != part.bytes.start {
                return None;
            }
            edit.shifts(part, part.bytes.start, edit.bytes.start, shifts)?;
            *end = part.bytes.end;
            *complete = part.terminal;
        }
        for (file, (shifts, end, complete)) in pending {
            if !complete {
                return None;
            }
            apply(&self.manifest.reads.get(file)?.path, &shifts, end)?;
        }
        Some(())
    }

    fn remap_imports(
        imports: &mut FileImports,
        shifts: &[(usize, usize, usize)],
        end: usize,
    ) -> Option<()> {
        for loader in &mut imports.loaders {
            loader.at = remap(shifts, end, loader.at)?;
        }
        for event in &mut imports.verb_reader_events {
            event.at = remap(shifts, end, event.at)?;
        }
        if let Some(
            ProjectDocumentEnd::Root(at)
            | ProjectDocumentEnd::Child(at)
            | ProjectDocumentEnd::Loader(at),
        ) = &mut imports.document_end
        {
            *at = remap(shifts, end, *at)?;
        }
        Some(())
    }

    pub(super) fn remap_chapter(&self, path: &Path, imports: &mut FileImports) -> Option<()> {
        self.remap_edits(|edited, shifts, end| {
            if edited == path {
                Self::remap_imports(imports, shifts, end)?;
            }
            Some(())
        })
    }

    fn measure(&self, sources: &Sources) -> Option<(usize, usize)> {
        let layout = self.manifest.layout.as_ref()?;
        let (mut capacity, tail) = layout.separators()?;
        for (index, part) in layout.parts.iter().enumerate() {
            let path = &self.manifest.reads.get(part.file)?.path;
            let edit = self.edits.get(&index);

            let bytes = match edit {
                Some(edit)
                    if part.passive
                        || part.blocks.is_some()
                        || matches!(layout.frozen.get(&index), Some(FrozenPart::Digest(_)))
                            && edit.bytes.len() == part.bytes.len() =>
                {
                    edit.bytes.clone()
                }
                Some(_) => return None,
                None => part.bytes.clone(),
            };
            let valid = sources
                .with_bytes(path, |source| {
                    (!part.passive && edit.is_none()
                        || part.terminal == (bytes.end == source.len()))
                        && source.get(bytes.clone()).is_some()
                        && [bytes.start, bytes.end]
                            .into_iter()
                            .all(|offset| !matches!(source.get(offset), Some(0x80..=0xbf)))
                })
                .ok()?;
            if !valid {
                return None;
            }
            capacity = capacity.checked_add(bytes.len())?;
        }
        Some((capacity, tail))
    }

    fn prepare_edits(
        &mut self,
        sources: &Sources,
        graph: Option<&mut PreparedGraph>,
    ) -> Option<()> {
        if sources.trace && !self.edits.is_empty() {
            let changes = self.edits.values().flat_map(|edit| &edit.changes);
            let reads: usize = changes.clone().map(|change| change.readers).sum();
            eprintln!(
                "trace: project-invalidation: parts={}, writes={}, dependent-reads={reads}",
                self.edits.len(),
                changes.count()
            );
        }
        if !self.edits.is_empty()
            && let Some(graph) = graph
        {
            self.remap_edits(|path, shifts, end| {
                if let Some(file) = graph.files.get_mut(path) {
                    Self::remap_imports(&mut file.imports, shifts, end)?;
                }
                Some(())
            })?;
        }
        let layout = self.manifest.layout.as_mut()?;
        for change in self.edits.values().flat_map(|edit| &edit.changes) {
            for at in &change.version_updates {
                let blocks = layout.parts.get_mut(at.part as usize)?.blocks.as_mut()?;
                let (Effect::Write(_, Some(version), _)
                | Effect::Read(
                    _,
                    Some(version),
                    Dependency::Present | Dependency::Invocation,
                    _,
                )) = blocks.effects.get_mut(at.event as usize)?
                else {
                    return None;
                };
                change.update(version);
            }
        }
        Some(())
    }

    pub(super) fn apply(
        &mut self,
        sources: &Sources,
        mut graph: Option<&mut PreparedGraph>,
    ) -> Option<blake3::Hash> {
        if graph.as_ref().is_some_and(|graph| !graph.source.is_empty()) {
            return None;
        }
        let (capacity, tail) = self.measure(sources)?;
        self.prepare_edits(sources, graph.as_deref_mut())?;
        let layout = self.manifest.layout.as_mut()?;
        let mut hash = blake3::Hasher::new();
        let mut full = graph.as_ref().map(|_| SegmentStorage::default());
        let mut shifts = Vec::new();
        let mut prior = 0;
        let mut current = 0usize;
        let mut append = |text: &str, offered| {
            hash.update(text.as_bytes());
            if let Some(full) = &mut full {
                full.push_str(text, offered);
            }
        };
        for (index, part) in layout.parts.iter_mut().enumerate() {
            let start = part.start;
            let gap = start.checked_sub(prior)?;
            prior = start.checked_add(part.bytes.len())?;
            current = current.checked_add(gap)?;
            for _ in 0..gap {
                append("\n", None);
            }
            let path = &self.manifest.reads.get(part.file)?.path;
            let slot = sources.slot(path).ok()?;
            let source = slot.load(path, sources).ok()?;
            if let Some(edit) = self.edits.get_mut(&index) {
                if graph.is_some() {
                    edit.shifts(part, part.start, current, &mut shifts)?;
                }
                part.bytes = edit.bytes.clone();
                if let Some(blocks) = &mut part.blocks {
                    blocks.gaps = edit.gaps.take()?;
                    if blocks.isolated {
                        blocks.digest =
                            blake3::hash(source.bytes().get(part.bytes.clone())?).into();
                    }
                    for change in &edit.changes {
                        let slot = blocks.definitions.get_mut(change.position)?;
                        slot.digest = change.digest;
                        slot.interface.arity = change.arity;
                        let Effect::Write(_, Some(version), _) =
                            blocks.effects.get_mut(slot.writer.event as usize)?
                        else {
                            return None;
                        };
                        change.update(version);
                    }
                }
            }
            part.start = current;
            if let Some(FrozenPart::EndInput(at)) = layout.frozen.get(&index) {
                if !part.terminal || part.bytes != (0..source.bytes().len()) {
                    return None;
                }
                append(&stopped_text(source.bytes(), *at)?, None);
                current = current.checked_add(part.bytes.len())?;
                continue;
            }
            let offered = if graph.is_some()
                && part.bytes.len() >= 1024
                && part.bytes.len() >= source.bytes().len() / 4
                && let OriginalBytes::Text(text) = source.shared_bytes()
            {
                Some((text, part.bytes.start))
            } else {
                None
            };
            append(
                std::str::from_utf8(source.bytes().get(part.bytes.clone())?).ok()?,
                offered,
            );
            current = current.checked_add(part.bytes.len())?;
        }
        for _ in 0..tail {
            append("\n", None);
        }
        let old_end = layout.end;
        layout.end = current.checked_add(tail)?;
        if layout.end != capacity {
            return None;
        }
        if let Some(graph) = graph.as_mut() {
            remap_graph(graph, &shifts, old_end)?;
            graph.source.replace_storage(full?);
        }
        Some(hash.finalize())
    }
}
