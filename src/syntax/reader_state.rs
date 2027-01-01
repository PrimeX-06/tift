use super::{
    CatcodeTerminator, ConditionalBindings, Config, EnvironmentReaders, Range, arguments,
    control_runs, protection_tape,
};
use crate::source::dependencies::{ReaderSettings, RevisionScan, SourceRevision};
use std::sync::{Arc, Weak};

type Ranges = Vec<Range<usize>>;

type BindingPage<Value> = std::collections::HashMap<String, Value>;

#[derive(Clone)]
pub(super) struct BindingPages<Value> {
    pub(super) pages: [Option<Arc<BindingPage<Value>>>; 8],
    pub(super) len: usize,
}

impl<Value> Default for BindingPages<Value> {
    fn default() -> Self {
        Self {
            pages: Default::default(),
            len: 0,
        }
    }
}

impl<Value: Clone> BindingPages<Value> {
    pub(super) fn page(name: &str) -> usize {
        let bytes = name.as_bytes();
        (bytes.len()
            ^ usize::from(bytes.first().copied().unwrap_or_default())
            ^ usize::from(bytes.last().copied().unwrap_or_default()))
            & 7
    }

    pub(super) fn get(&self, name: &str) -> Option<&Value> {
        self.pages[Self::page(name)].as_ref()?.get(name)
    }

    pub(super) fn get_mut(&mut self, name: &str) -> Option<&mut Value> {
        let page = self.pages[Self::page(name)].as_mut()?;
        if Arc::get_mut(page).is_none() && !page.contains_key(name) {
            return None;
        }
        Arc::make_mut(page).get_mut(name)
    }

    pub(super) fn get_or_insert(&mut self, name: &str, initial: Value) -> &mut Value {
        let page = self.pages[Self::page(name)].get_or_insert_with(Arc::default);
        Arc::make_mut(page)
            .entry(name.to_owned())
            .or_insert_with(|| {
                self.len += 1;
                initial
            })
    }

    pub(super) fn remove(&mut self, name: &str) {
        let slot = &mut self.pages[Self::page(name)];
        if let Some(page) = slot {
            if Arc::get_mut(page).is_none() && !page.contains_key(name) {
                return;
            }
            let entries = Arc::make_mut(page);
            self.len -= usize::from(entries.remove(name).is_some());
            if entries.is_empty() {
                *slot = None;
            }
        }
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&String, &Value)> {
        self.pages.iter().flatten().flat_map(|page| page.iter())
    }
}

pub(super) struct Prefix {
    pub(super) end: usize,
    pub(super) ranges: Weak<Ranges>,
}

#[derive(Default)]
pub(super) enum ScanRanges {
    #[default]
    Empty,
    Owned(Ranges),
    Extended(Arc<Ranges>, Prefix),
}

impl std::ops::Deref for ScanRanges {
    type Target = [Range<usize>];

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Empty => &[],
            Self::Owned(ranges) => ranges,
            Self::Extended(ranges, _) => ranges,
        }
    }
}

impl ScanRanges {
    pub(super) fn finish(prefix: Option<&Arc<Ranges>>, end: usize, mut tail: Ranges) -> Self {
        crate::ranges::merge_ranges(&mut tail);
        let Some(previous) = prefix else {
            return Self::Owned(tail);
        };
        let proof = || Prefix {
            end,
            ranges: Arc::downgrade(previous),
        };
        let Some(first) = tail.first() else {
            return Self::Extended(Arc::clone(previous), proof());
        };
        let separate = previous.last().is_none_or(|last| last.end < first.start);
        let extends = separate && first.start >= end;
        if !previous.is_empty() {
            let mut joined = Vec::with_capacity(previous.len() + tail.len());
            joined.extend_from_slice(previous);
            joined.append(&mut tail);
            tail = joined;
        }
        if !separate {
            crate::ranges::merge_ranges(&mut tail);
        }
        if extends {
            Self::Extended(Arc::new(tail), proof())
        } else {
            Self::Owned(tail)
        }
    }

    pub(super) fn into_owned(self) -> Ranges {
        match self {
            Self::Empty => Vec::new(),
            Self::Owned(ranges) => ranges,
            Self::Extended(ranges, _) => Arc::unwrap_or_clone(ranges),
        }
    }

    pub(super) fn into_shared(self) -> (Arc<Ranges>, Option<Prefix>) {
        match self {
            Self::Extended(ranges, proof) => (ranges, Some(proof)),
            other => (Arc::new(other.into_owned()), None),
        }
    }

    pub(super) fn make_mut(&mut self) -> &mut Ranges {
        if !matches!(self, Self::Owned(_)) {
            *self = Self::Owned(std::mem::take(self).into_owned());
        }
        let Self::Owned(ranges) = self else {
            unreachable!()
        };
        ranges
    }
}

#[derive(Clone, Copy)]
pub(super) enum ScopeEnd {
    Fixed(&'static str),
    Environment,
}

impl ScopeEnd {
    pub(super) const fn save(kind: CatcodeTerminator<'_>) -> Self {
        match kind {
            CatcodeTerminator::Fixed(text) => Self::Fixed(text),
            CatcodeTerminator::Environment(_) => Self::Environment,
        }
    }

    pub(super) fn restore(self, source: &str, at: usize) -> CatcodeTerminator<'_> {
        match self {
            Self::Fixed(text) => CatcodeTerminator::Fixed(text),
            Self::Environment => CatcodeTerminator::Environment(
                super::env_at(source, at)
                    .expect("validated environment opener")
                    .0,
            ),
        }
    }
}

type SavedScope = (ScopeEnd, bool, usize);
type Scope<'a> = (CatcodeTerminator<'a>, bool, usize);

pub(super) struct ScopeStack<'a> {
    source: &'a str,
    inherited: &'a [SavedScope],
    top: std::cell::OnceCell<Scope<'a>>,
    local: Vec<Scope<'a>>,
}

pub(super) struct ScopeDelta {
    keep: usize,
    added: Vec<SavedScope>,
}

impl<'a> ScopeStack<'a> {
    pub(super) const fn new(source: &'a str, inherited: &'a [SavedScope]) -> Self {
        Self {
            source,
            inherited,
            top: std::cell::OnceCell::new(),
            local: Vec::new(),
        }
    }

    pub(super) const fn len(&self) -> usize {
        self.inherited.len() + self.local.len()
    }

    pub(super) const fn is_empty(&self) -> bool {
        self.inherited.is_empty() && self.local.is_empty()
    }

    fn restore(&self, &(kind, drawing, at): &SavedScope) -> Scope<'a> {
        (kind.restore(self.source, at), drawing, at)
    }

    pub(super) fn drawing(&self) -> bool {
        self.local.last().map_or_else(
            || self.inherited.last().is_some_and(|scope| scope.1),
            |scope| scope.1,
        )
    }

    pub(super) fn first(&self) -> Option<Scope<'a>> {
        self.inherited
            .first()
            .map(|scope| self.restore(scope))
            .or_else(|| self.local.first().copied())
    }

    pub(super) fn last(&self) -> Option<Scope<'a>> {
        self.local.last().copied().or_else(|| {
            let saved = self.inherited.last()?;
            Some(*self.top.get_or_init(|| self.restore(saved)))
        })
    }

    pub(super) fn push(&mut self, scope: Scope<'a>) {
        self.local.push(scope);
    }

    pub(super) fn pop(&mut self) -> Option<usize> {
        if let Some(scope) = self.local.pop() {
            return Some(scope.2);
        }
        let (last, prefix) = self.inherited.split_last()?;
        self.inherited = prefix;
        self.top.take();
        Some(last.2)
    }

    pub(super) fn settled(&self) -> bool {
        self.local.iter().all(|&(kind, _, at)| match kind {
            CatcodeTerminator::Fixed(_) => true,
            CatcodeTerminator::Environment(name) => super::env_at(self.source, at)
                .is_some_and(|(opened, begin, _)| begin && opened == name),
        })
    }

    pub(super) fn delta(&self) -> ScopeDelta {
        ScopeDelta {
            keep: self.inherited.len(),
            added: self
                .local
                .iter()
                .map(|&(kind, drawing, at)| (ScopeEnd::save(kind), drawing, at))
                .collect(),
        }
    }
}

pub(super) enum Branch<'a, Value> {
    Inherited(&'a Value),
    Owned(Value),
}

impl<'a, Value: Default> Branch<'a, Value> {
    pub(super) fn resume(entry: Option<&'a Value>) -> Self {
        entry.map_or_else(|| Self::Owned(Value::default()), Self::Inherited)
    }

    pub(super) const fn changed(&self) -> Option<&Value> {
        match self {
            Self::Owned(value) => Some(value),
            Self::Inherited(_) => None,
        }
    }

    pub(super) fn finish(self) -> Option<Value> {
        match self {
            Self::Owned(value) => Some(value),
            Self::Inherited(_) => None,
        }
    }
}

impl<Value> std::ops::Deref for Branch<'_, Value> {
    type Target = Value;

    fn deref(&self) -> &Value {
        match self {
            Self::Owned(value) => value,
            Self::Inherited(value) => value,
        }
    }
}

impl<Value: Clone> std::ops::DerefMut for Branch<'_, Value> {
    fn deref_mut(&mut self) -> &mut Value {
        if let Self::Inherited(value) = self {
            *self = Self::Owned((*value).clone());
        }
        let Self::Owned(value) = self else {
            unreachable!()
        };
        value
    }
}

macro_rules! reader_fields {
    ($($field:ident: $ty:ty),+ $(,)?) => {
        #[derive(Clone, Default)]
        pub(super) struct ReaderState {
            pub(super) end: usize,
            pub(super) ranges: Arc<Ranges>,
            pub(super) scopes: Vec<SavedScope>,
            pub(super) at_delimits_verb: bool,
            $(pub(super) $field: $ty),+
        }

        pub(super) struct ReaderDelta {
            pub(super) end: usize,
            pub(super) ranges: Option<Arc<Ranges>>,
            pub(super) scopes: ScopeDelta,
            pub(super) at_delimits_verb: bool,
            $(pub(super) $field: Option<$ty>),+
        }

        impl ReaderDelta {
            fn apply(self, state: &mut ReaderState, ranges: &Arc<Ranges>) {
                state.end = self.end;
                state.ranges = self.ranges.unwrap_or_else(|| Arc::clone(ranges));
                if self.scopes.keep == 0 && !self.scopes.added.is_empty() {
                    state.scopes = self.scopes.added;
                } else {
                    state.scopes.truncate(self.scopes.keep);
                    state.scopes.extend(self.scopes.added);
                }
                state.at_delimits_verb = self.at_delimits_verb;
                $(if let Some(value) = self.$field { state.$field = value; })+
            }
        }
    };
}

reader_fields! {
    signatures: arguments::SignatureBindings,
    environments: EnvironmentReaders,
    commands: protection_tape::RedefinedCommands,
    visual: crate::packages::visual_languages::Overrides,
    conditions: ConditionalBindings,
    packages: crate::packages::ContextIndex,
    active_conditions: Vec<super::ActiveCondition>,
    package_verbatim: std::collections::HashMap<String, crate::config::VerbatimTerminator>,
    short_verbatim: std::collections::HashSet<char>,
    document_short_verbatim: Vec<(char, bool)>,
}

impl ReaderState {
    fn plain_alias(&self, source: &str, start: usize, end: usize, config: &Config) -> bool {
        if start < self.end
            || !source[self.end..start]
                .bytes()
                .all(|byte| byte.is_ascii_whitespace())
            || self.conditions.has_global_prefix()
            || self.conditions.assigned("let")
            || self.signatures.contains(false, "let")
            || !self.active_conditions.is_empty()
            || !self.short_verbatim.is_empty()
        {
            return false;
        }
        let Some((target, target_end)) = super::command_at(source, super::skip_trivia(source, end))
        else {
            return false;
        };
        let mut operand = super::skip_trivia(source, target_end);
        if source.as_bytes().get(operand) == Some(&b'=') {
            operand = super::skip_trivia(source, operand + 1);
        }
        let Some((value, finish)) = super::command_at(source, operand) else {
            return false;
        };
        target != "let"
            && value != "let"
            && finish < source.len()
            && source.as_bytes()[finish].is_ascii_whitespace()
            && super::let_declaration_end(source, "let", end) == Some(finish)
            && !self.signatures.contains(false, target)
            && !self.conditions.assigned(target)
            && self.signatures.signature_only(value)
            && self.conditions.meaning(value, config) == super::ConditionalMeaning::Ordinary
            && ["let", target, value].into_iter().all(|key| {
                (key == value || !self.commands.contains(key))
                    && !self.visual.contains(key)
                    && !config.syntax.commands.contains_key(key)
                    && !config.protect.commands.iter().any(|name| name == key)
                    && (key == "let"
                        || key.bytes().all(|byte| byte.is_ascii_alphabetic())
                            && super::declaration_ordinary_binding_name(key)
                            && !control_runs::ordinary_control(key)
                            && key != "verb")
            })
    }

    fn invalidated_by_let(&self, source: &str, verified: usize, config: &Config) -> bool {
        let restart = verified.saturating_sub(3).max(self.end);
        memchr::memmem::find_iter(&source.as_bytes()[restart..], br"\let").any(|offset| {
            let start = restart + offset;
            super::command_at(source, start).is_some_and(|(name, end)| {
                name.trim_end_matches('*') == "let"
                    && (name != "let" || !self.plain_alias(source, start, end, config))
            })
        })
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "Each independent syntax signal can coexist with every other signal."
)]
pub struct ReaderSignals {
    pub(crate) constructed: bool,
    pub(super) markup: bool,
    pub(crate) translation: bool,
    custom: u32,
    pending_catcode: Option<usize>,
    pub(super) double_shift: bool,
    pub(super) verbatim: VerbatimSignals,
    document: super::context_verbatim::DocumentProbe,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct VerbatimSignals {
    pub(super) path: bool,
    pub(super) context: bool,
}

impl ReaderSignals {
    fn unfinished_integer(source: &str, start: usize) -> bool {
        let mut cursor = super::skip_trivia(source, start);
        while matches!(source.as_bytes().get(cursor), Some(b'+' | b'-')) {
            cursor = super::skip_trivia(source, cursor + 1);
        }
        matches!(&source[cursor..], "" | "'" | "\"" | "`" | "`\\")
    }

    fn unfinished_marker(source: &str, start: usize) -> bool {
        let Some((target, end)) = super::literal_integer(source, start) else {
            return Self::unfinished_integer(source, start);
        };
        if end == source.len() {
            return (0..=i64::from(b'~')).contains(&target);
        }
        if !u8::try_from(target).is_ok_and(|byte| byte.is_ascii_punctuation() && byte != b'^') {
            return false;
        }
        let cursor = super::skip_trivia(source, end);
        let value = cursor + usize::from(source.as_bytes().get(cursor) == Some(&b'='));
        let Some((category, finish)) = super::literal_integer(source, value) else {
            return Self::unfinished_integer(source, value);
        };
        let suffix = &source[finish..];
        category == 7 && (r"\relax".starts_with(suffix) || r"\catcode".starts_with(suffix))
    }

    pub(crate) fn append(&mut self, source: &str, start: usize) {
        use crate::source::character_reader::{CARETS, CATCODE, CharacterState, marker_pair};
        if start == source.len() {
            return;
        }
        let found = |needle: &str| {
            let overlap = source.floor_char_boundary(start.saturating_sub(needle.len() - 1));
            source[overlap..].contains(needle)
        };
        self.constructed = self.constructed || found(r"\csname");
        self.markup =
            self.markup || memchr::memchr2(b'\\', b'%', &source.as_bytes()[start..]).is_some();
        if !self.translation {
            let tail = &source.as_bytes()[start.saturating_sub(1)..];
            if CARETS.find(tail).is_some() || marker_pair(self.custom, tail) {
                self.translation = true;
            } else {
                let overlap = start.saturating_sub(CATCODE.needle().len() - 1);
                let from = self
                    .pending_catcode
                    .take()
                    .map_or(overlap, |at| at.min(overlap));
                for offset in CATCODE.find_iter(&source.as_bytes()[from..]) {
                    let at = from + offset;
                    let operand = at + CATCODE.needle().len();
                    let Some((code, category, end)) =
                        super::literal_catcode_assignment(source, operand, false)
                    else {
                        if Self::unfinished_marker(source, operand) {
                            self.pending_catcode.get_or_insert(at);
                        }
                        continue;
                    };
                    if !matches!(category, 0 | 7) || code == u32::from(b'^') {
                        continue;
                    }
                    let Ok(marker) = u8::try_from(code) else {
                        continue;
                    };
                    let mask = CharacterState::mask(marker);
                    if mask == 0 || self.custom & mask != 0 {
                        continue;
                    }
                    if end == source.len() && !source.as_bytes()[end - 1].is_ascii_whitespace()
                        || category == 7 && matches!(&source[end..], r"\relax" | r"\catcode")
                    {
                        self.pending_catcode.get_or_insert(at);
                        continue;
                    }
                    if category != 7 {
                        continue;
                    }
                    if marker_pair(mask, &source.as_bytes()[end..]) {
                        self.translation = true;
                        break;
                    }
                    self.custom |= mask;
                }
            }
            if self.translation {
                self.custom = 0;
                self.pending_catcode = None;
            }
        }
        self.double_shift = self.double_shift || found("$$");
        self.verbatim.path = self.verbatim.path || found(r"\path");
        self.verbatim.context = self.document.append(source, start);
    }
}

#[derive(Default)]
pub(super) struct Continuation {
    signals: ReaderSignals,
    settings: Option<Arc<ReaderSettings>>,
    state: Option<Arc<ReaderState>>,
    suspended: Arc<SuspendedReads>,
    verified_runs: VerifiedRuns,
    mapped: Option<Box<MappedRuns>>,
    verified: usize,
    supported: bool,
}
pub(super) struct ReadTransaction {
    pub(super) signals: ReaderSignals,
    pub(super) start: usize,
    pub(super) entry: Option<Arc<ReaderState>>,
    pub(super) delta: std::cell::Cell<Option<Box<ReaderDelta>>>,
    invalidated: std::cell::Cell<bool>,
    previous: Arc<SuspendedReads>,
    pending: std::cell::Cell<Vec<PendingRead>>,
    runs: std::cell::Cell<VerifiedRuns>,
}

impl ReadTransaction {
    pub(super) fn invalidate(&self) {
        self.delta.set(None);
        self.invalidated.set(true);
    }
}

impl Continuation {
    pub(super) fn settings(&self) -> Arc<ReaderSettings> {
        Arc::clone(
            self.settings
                .as_ref()
                .expect("reader settings initialized by begin"),
        )
    }

    fn clear_progress(&mut self) {
        self.state = None;
        self.suspended = Arc::default();
        self.verified_runs = VerifiedRuns::default();
        self.mapped = None;
        self.verified = 0;
    }

    pub(super) fn boundary(&self) -> Option<usize> {
        self.state.as_ref().map(|state| state.end)
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(super) fn sealed_for_segments(&self, end: usize, ranges: &Arc<Ranges>) -> bool {
        self.supported
            && self.verified == end
            && self.suspended.through == end
            && self.suspended.operations.is_empty()
            && !self.signals.translation
            && !self.signals.constructed
            && !self.signals.verbatim.context
            && self.state.as_ref().is_some_and(|saved| {
                let context = saved.packages.at(end);
                saved.end == end
                    && Arc::ptr_eq(&saved.ranges, ranges)
                    && saved.scopes.is_empty()
                    && saved.active_conditions.is_empty()
                    && !saved.conditions.has_global_prefix()
                    && saved.short_verbatim.is_empty()
                    && saved.document_short_verbatim.is_empty()
                    && context.environment().is_none()
                    && !context.possibly_has_package("codedescribe")
            })
    }

    pub(super) fn begin(
        &mut self,
        source: &str,
        previous: usize,
        config: &Config,
        signals: ReaderSignals,
    ) -> Option<ReadTransaction> {
        if self
            .settings
            .as_ref()
            .is_none_or(|options| !options.matches(config))
        {
            *self = Self {
                signals,
                settings: Some(Arc::new(config.into())),
                supported: super::declarations::checkpoint_config_supported(config),
                state: None,
                suspended: Arc::default(),
                verified_runs: VerifiedRuns::default(),
                mapped: None,
                verified: 0,
            };
        }

        if self.signals.translation != signals.translation
            || self.signals.verbatim != signals.verbatim
            || self.verified > previous
            || self.suspended.through > previous
            || self.suspended.through > source.len()
            || !source.is_char_boundary(self.verified)
            || self
                .state
                .as_ref()
                .is_some_and(|saved| saved.invalidated_by_let(source, self.verified, config))
        {
            self.signals = signals;
            self.clear_progress();
        }
        if !self.supported {
            return None;
        }
        if signals.translation {
            let mapped = self.mapped.get_or_insert_default();
            if mapped.raw_end > previous {
                **mapped = MappedRuns::default();
            }
            return None;
        }
        Some(ReadTransaction {
            signals,
            start: self.boundary().unwrap_or_default(),
            entry: self.state.as_ref().map(Arc::clone),
            delta: std::cell::Cell::default(),
            invalidated: std::cell::Cell::new(false),
            previous: Arc::clone(&self.suspended),
            pending: std::cell::Cell::default(),
            runs: std::cell::Cell::new(std::mem::take(&mut self.verified_runs)),
        })
    }

    pub(super) fn mapped(&mut self) -> Option<&mut MappedRuns> {
        self.mapped.as_deref_mut()
    }

    pub(super) fn commit(
        &mut self,
        transaction: Option<ReadTransaction>,
        end: usize,
        ranges: &Arc<Ranges>,
    ) -> bool {
        let Some(read) = transaction else {
            return false;
        };
        if !Arc::ptr_eq(&self.suspended, &read.previous) {
            return false;
        }
        drop(read.entry);
        self.signals = read.signals;
        if read.invalidated.get() {
            self.clear_progress();
            return false;
        }
        self.suspended = Arc::new(SuspendedReads {
            operations: read.pending.into_inner(),
            through: end,
        });
        let runs = read.runs.into_inner();
        if self.suspended.operations.is_empty() {
            self.verified_runs.bodies = runs.bodies;
            self.verified_runs.pending_body = runs.pending_body;
        } else {
            self.verified_runs = runs;
        }
        let Some(delta) = read.delta.into_inner() else {
            return false;
        };
        if self
            .suspended
            .operations
            .first()
            .is_some_and(|pending| pending.command.start < delta.end)
        {
            return false;
        }
        let state = self.state.get_or_insert_default();
        delta.apply(Arc::make_mut(state), ranges);
        self.verified = end;
        true
    }
}

#[derive(Default)]
struct SuspendedReads {
    through: usize,
    operations: Vec<PendingRead>,
}

#[derive(Default)]
struct VerifiedRuns {
    bodies: DeclarationBodies,
    pending_body: Option<super::BraceCursor>,
    blocks: Vec<VerifiedRun>,
    high_names: Vec<u64>,
    names: Vec<Range<u32>>,
    recent: [u8; 32],
    messages: Vec<MessageOperand>,
    payloads: Vec<LiteralPayload>,
    content: Vec<Range<u32>>,
}

#[derive(Default)]
pub struct DeclarationBodies(Vec<(u32, u32, Range<u32>)>);

impl DeclarationBodies {
    pub(super) fn supports(name: &str) -> bool {
        matches!(
            name.trim_end_matches('*'),
            "def"
                | "gdef"
                | "edef"
                | "xdef"
                | "newcommand"
                | "renewcommand"
                | "providecommand"
                | "NewDocumentCommand"
                | "RenewDocumentCommand"
                | "ProvideDocumentCommand"
                | "DeclareDocumentCommand"
        )
    }

    pub(super) fn get(&self, start: usize, end: usize) -> Option<Range<usize>> {
        let index = self
            .0
            .binary_search_by_key(&start, |entry| entry.0 as usize)
            .ok()?;
        let (_, header, body) = &self.0[index];
        (*header as usize == end).then_some(body.start as usize..body.end as usize)
    }
}

impl Continuation {
    pub(super) const fn bodies(&self) -> &DeclarationBodies {
        &self.verified_runs.bodies
    }
}

struct LiteralPayload {
    start: u32,
    end: u32,
    kind: PayloadKind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PayloadKind {
    Braced(u8),
    Verb,
    LiteralGroup,
    Environment(EnvironmentDelimiter, u16),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum EnvironmentDelimiter {
    Literal,
    Unindented,
    Indented,
    Exact,
}

impl PayloadKind {
    pub(super) fn literal(signature: &super::xparse::Signature) -> Option<Self> {
        let mut count = 0u8;
        for slot in signature.checkpoint_slots()? {
            if slot != b'm' {
                return None;
            }
            count = count.checked_add(1)?;
        }
        (count != 0).then_some(Self::Braced(count))
    }

    pub(super) fn font(name: &str) -> Option<Self> {
        if !matches!(
            name,
            "DeclareMathAlphabet"
                | "SetMathAlphabet"
                | "DeclareSymbolFont"
                | "SetSymbolFont"
                | "DeclareMathSymbol"
                | "DeclareMathAccent"
                | "DeclareMathDelimiter"
                | "DeclareMathRadical"
                | "DeclareMathSizes"
                | "DeclareMathVersion"
        ) {
            return None;
        }
        let grammar = crate::packages::scientific::math_signature(name)?;
        if grammar.shape.len() != grammar.domains.len()
            || !grammar.shape.bytes().all(|slot| slot == b'm')
            || !grammar.domains.bytes().all(|domain| domain == b'U')
        {
            return None;
        }
        Some(Self::Braced(u8::try_from(grammar.shape.len()).ok()?))
    }
}

struct MessageOperand {
    command: Range<u32>,
    finish: u32,
    content: Range<u16>,
}

struct VerifiedRun {
    bytes: Range<u32>,
    names: u64,
}

impl VerifiedRuns {
    const LIMIT: usize = 8192;
    const BLOCK_LIMIT: usize = 192 * 1024 / size_of::<VerifiedRun>();

    fn push(&mut self, draft: &RunDraft) {
        let len = draft.cursor.saturating_sub(draft.start);
        if (len >= 64 || len >= 8 && (draft.grouped || draft.names != 0))
            && let Ok(start) = u32::try_from(draft.start)
            && let Ok(end) = u32::try_from(draft.cursor)
            && self.blocks.len() < Self::BLOCK_LIMIT
        {
            let merge = self
                .blocks
                .last()
                .is_some_and(|prior| prior.bytes.end == start);
            let low = u64::try_from(draft.names & u128::from(u64::MAX)).expect("low 64 bits");
            let high = (draft.names >> u64::BITS) as u64;
            if high != 0 {
                let index = self.blocks.len() - usize::from(merge);
                self.high_names.resize(index + 1, 0);
                self.high_names[index] |= high;
            }
            if merge && let Some(prior) = self.blocks.last_mut() {
                prior.bytes.end = end;
                prior.names |= low;
                return;
            }
            if self.blocks.len() == self.blocks.capacity() && self.blocks.len() == Self::LIMIT {
                self.blocks.reserve_exact(Self::BLOCK_LIMIT - Self::LIMIT);
            }
            self.blocks.push(VerifiedRun {
                bytes: start..end,
                names: low,
            });
        }
    }

    fn symbol(&mut self, source: &str, span: Range<usize>) -> Option<u128> {
        let name = source.get(span.clone())?;
        if name.is_empty() {
            return None;
        }
        let bucket = control_runs::binding_slot(name);
        let matches =
            |saved: &Range<u32>| source.get(saved.start as usize..saved.end as usize) == Some(name);
        let cached = usize::from(self.recent[bucket]);
        if self.names.get(cached).is_some_and(matches) {
            return Some(1u128 << cached);
        }
        let index = if let Some(index) = self.names.iter().position(matches) {
            index
        } else {
            let index = self.names.len();
            if index >= u128::BITS as usize {
                return None;
            }
            self.names
                .push(u32::try_from(span.start).ok()?..u32::try_from(span.end).ok()?);
            index
        };
        self.recent[bucket] = u8::try_from(index).ok()?;
        Some(1u128 << index)
    }
}

#[derive(Default)]
struct RunDraft {
    start: usize,
    cursor: usize,
    names: u128,
    grouped: bool,
}

#[derive(Default)]
pub(super) struct MappedRuns {
    raw: VerifiedRuns,
    raw_end: usize,
    analysis: VerifiedRuns,
    reader: Continuation,
    openings: Option<(usize, Vec<Range<usize>>)>,
    hash: blake3::Hasher,
    projection: Option<ProjectionGuard>,
    staged: Option<usize>,
    pub(super) passive: Option<super::passive_runs::PassiveRuns>,
    pub(super) measured: MappedWork,
}

struct ProjectionGuard {
    end: usize,
    engine: crate::config::EngineProfile,
    sequences: Arc<[crate::source_document::Translation]>,
}

impl ProjectionGuard {
    fn capture(document: &super::SourceDocument) -> Option<Self> {
        let ranges = document.translated_ranges();
        if size_of_val(ranges) > 64 * 1024 {
            return None;
        }
        Some(Self {
            end: document.len(),
            engine: document.engine().resolve(document.as_str()),
            sequences: document.shared_translations(),
        })
    }

    fn extends(&self, previous: &Self) -> bool {
        self.end >= previous.end
            && self.engine == previous.engine
            && self.sequences.starts_with(&previous.sequences)
            && self
                .sequences
                .get(previous.sequences.len())
                .is_none_or(|next| next.source.start >= previous.end)
    }
}

impl MappedRuns {
    pub(super) fn stage(&mut self, document: &super::SourceDocument) {
        let next = ProjectionGuard::capture(document);
        let stable = self.raw_end == document.len()
            && self
                .projection
                .as_ref()
                .zip(next.as_ref())
                .is_some_and(|(old, new)| new.extends(old));
        let text = document.analysis_text();
        let through = self.advance(text, stable);
        if through == 0 || !text[..through].ends_with('\n') {
            self.passive = None;
        }
        self.projection = next;
        self.staged = Some(through);
    }

    pub(super) fn begin_analysis(
        &mut self,
        text: &str,
        config: &Config,
        eligible: bool,
        inferred: bool,
    ) -> Option<ReadTransaction> {
        let through = self.staged.unwrap_or_default();
        if inferred {
            if !eligible || through == 0 || through != text.len() {
                self.discard_analysis();
            }
            return None;
        }
        if !eligible || through == 0 {
            self.discard_analysis();
        }
        if !eligible {
            return None;
        }
        let mut signals = self.reader.signals;
        let start = if self.reader.settings.is_some() {
            through
        } else {
            0
        };
        signals.append(text, start);
        if signals.translation {
            self.discard_analysis();
            return None;
        }
        self.reader.begin(text, start, config, signals)
    }

    pub(super) fn replay_prefix(
        &self,
        text: &str,
        config: &Config,
        rules: &[super::InferredEnvironmentProtection],
        earlier: Option<&Arc<ReaderState>>,
    ) -> Option<ReadTransaction> {
        if self.staged != Some(text.len()) || !self.reader.settings.as_ref()?.matches(config) {
            return None;
        }
        let entry = self.reader.state.iter().chain(earlier).find(|entry| {
            entry.end > 0 && !super::environment_opened_in(text, rules, None, entry.end)
        })?;
        Some(ReadTransaction {
            signals: self.reader.signals,
            start: entry.end,
            entry: Some(Arc::clone(entry)),
            delta: std::cell::Cell::default(),
            invalidated: std::cell::Cell::new(true),
            previous: Arc::default(),
            pending: std::cell::Cell::default(),
            runs: std::cell::Cell::default(),
        })
    }

    pub(super) fn commit_analysis(
        &mut self,
        read: ReadTransaction,
        end: usize,
        ranges: &Arc<Ranges>,
    ) {
        self.openings = None;
        self.reader.commit(Some(read), end, ranges);
    }

    pub(super) fn capture_openings(&mut self, record: &super::ReaderOpenings) {
        if record.resumed != 0 || record.incomplete || record.reached.is_empty() {
            return;
        }
        if let Some(end) = self.reader.boundary() {
            let count = record.reached.partition_point(|range| range.start < end);
            if (1..=128).contains(&count)
                && record.reached[..count].iter().all(|span| span.end <= end)
            {
                self.openings = Some((end, record.reached[..count].to_vec()));
            }
        }
    }

    pub(super) fn restore_openings(&mut self, record: &mut super::ReaderOpenings) {
        if let Some((end, reached)) = self.openings.take()
            && end == record.resumed
        {
            record.resumed = 0;
            record.reached = reached;
        }
    }

    pub(super) fn discard_analysis(&mut self) {
        self.openings = None;
        self.reader = Continuation::default();
    }

    fn advance(&mut self, text: &str, stable: bool) -> usize {
        let previous =
            usize::try_from(self.hash.count()).expect("hashed bytes belong to one text buffer");
        if stable && text.is_char_boundary(previous) {
            let suffix = &text.as_bytes()[previous..];
            self.hash.update(suffix);
            self.measured.hashed += suffix.len();
            return previous;
        }
        let mut scan = RevisionScan::new(text, None);
        let unchanged = previous > 0
            && scan.matches(
                SourceRevision {
                    end: previous,
                    digest: self.hash.finalize(),
                },
                &mut self.measured.hashed,
            );
        self.hash = scan.finish(&mut self.measured.hashed);
        if unchanged {
            previous
        } else {
            self.analysis = VerifiedRuns::default();
            0
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct MappedWork {
    pub(super) hashed: usize,
    pub(super) visited: usize,
    pub(super) reused: usize,
    pub(super) resumed: usize,
}

enum RunSink<'read> {
    Transaction(&'read std::cell::Cell<VerifiedRuns>),
    Mapped(&'read mut VerifiedRuns),
}

pub(super) struct RunRecorder<'read> {
    sink: Option<RunSink<'read>>,
    through: usize,
    runs: VerifiedRuns,
    next: usize,
    draft: RunDraft,
    parents: Vec<RunDraft>,
    pub(super) reused: usize,
    pub(super) hits: usize,
}

impl<'read> RunRecorder<'read> {
    pub(super) fn begin(transaction: Option<&'read ReadTransaction>) -> Self {
        Self::resume(
            transaction.map(|read| RunSink::Transaction(&read.runs)),
            transaction.map_or(0, |read| read.previous.through),
            transaction.map_or(0, |read| read.start),
        )
    }

    pub(super) fn mapped(mapped: &'read mut MappedRuns, source: &str, raw: bool) -> Self {
        if raw {
            mapped.staged = None;
            let through = std::mem::replace(&mut mapped.raw_end, source.len());
            return Self::resume(Some(RunSink::Mapped(&mut mapped.raw)), through, 0);
        }
        let through = mapped.staged.take().unwrap_or_else(|| {
            mapped.projection = None;
            mapped.passive = None;
            mapped.advance(source, false)
        });
        Self::resume(Some(RunSink::Mapped(&mut mapped.analysis)), through, 0)
    }

    fn resume(mut sink: Option<RunSink<'read>>, through: usize, start: usize) -> Self {
        let mut runs = match sink.as_mut() {
            Some(RunSink::Transaction(slot)) => slot.take(),
            Some(RunSink::Mapped(slot)) => std::mem::take(*slot),
            None => VerifiedRuns::default(),
        };
        let completed = runs
            .bodies
            .0
            .partition_point(|entry| (entry.0 as usize) < start);
        runs.bodies.0.drain(..completed);
        if start != 0 && !runs.payloads.is_empty() {
            let completed = runs
                .payloads
                .partition_point(|entry| (entry.start as usize) < start);
            runs.payloads.drain(..completed);
        }
        if start != 0 && !runs.messages.is_empty() {
            let completed = runs
                .messages
                .partition_point(|entry| (entry.command.start as usize) < start);
            if completed != 0 {
                let removed = runs.messages[completed - 1].content.end;
                runs.messages.drain(..completed);
                runs.content.drain(..usize::from(removed));
                for message in &mut runs.messages {
                    message.content.start -= removed;
                    message.content.end -= removed;
                }
            }
        }
        let next = runs
            .blocks
            .partition_point(|block| (block.bytes.start as usize) < start);
        runs.blocks.drain(..next);
        runs.high_names.drain(..next.min(runs.high_names.len()));
        Self {
            sink,
            through,
            runs,
            next: 0,
            draft: RunDraft::default(),
            parents: Vec::new(),
            reused: 0,
            hits: 0,
        }
    }

    pub(super) fn candidate(&mut self, at: usize) -> bool {
        while let Some(block) = self.runs.blocks.get(self.next) {
            if block.bytes.start as usize >= at {
                return block.bytes.start as usize == at;
            }
            self.next += 1;
        }
        false
    }

    pub(super) fn body(
        &mut self,
        source: &str,
        start: usize,
        name: &str,
        end: usize,
    ) -> Option<Range<usize>> {
        if self.sink.is_none()
            || !DeclarationBodies::supports(name)
            || super::command_at(source, start) != Some((name, end))
        {
            return super::macro_body(source, name, end);
        }
        if let Some(body) = self.runs.bodies.get(start, end) {
            return Some(body);
        }
        let open = super::macro_body_start(source, name.trim_end_matches('*'), end)?;
        let body = super::BraceCursor::read(&mut self.runs.pending_body, source, open)?;
        let saved = &mut self.runs.bodies.0;
        if saved.len() < VerifiedRuns::LIMIT
            && body.len() >= 32
            && saved.last().is_none_or(|entry| (entry.0 as usize) < start)
            && let Ok(start) = u32::try_from(start)
            && let Ok(end) = u32::try_from(end)
            && let Ok(opening) = u32::try_from(body.start)
            && let Ok(finish) = u32::try_from(body.end)
        {
            saved.push((start, end, opening..finish));
        }
        Some(body)
    }

    pub(super) fn payload(
        &mut self,
        start: usize,
        limit: usize,
        kind: PayloadKind,
    ) -> Option<usize> {
        if start >= self.through {
            return None;
        }
        let index = self
            .runs
            .payloads
            .binary_search_by_key(&start, |saved| saved.start as usize)
            .ok()?;
        let saved = &self.runs.payloads[index];
        let finish = saved.end as usize;
        if saved.kind != kind || finish > self.through || finish >= limit {
            return None;
        }
        self.reused += finish - start;
        self.hits += 1;
        Some(finish)
    }

    fn save_payload(&mut self, start: usize, finish: usize, kind: PayloadKind) {
        let payloads = &mut self.runs.payloads;
        if self.sink.is_some()
            && start >= self.through
            && finish.saturating_sub(start) >= 16
            && payloads.len() < VerifiedRuns::LIMIT
            && payloads
                .last()
                .is_none_or(|prior| (prior.start as usize) < start)
            && let Ok(start) = u32::try_from(start)
            && let Ok(end) = u32::try_from(finish)
        {
            payloads.push(LiteralPayload { start, end, kind });
        }
    }

    pub(super) fn environment_payload(
        &mut self,
        source: &str,
        header: Range<usize>,
        delimiter: EnvironmentDelimiter,
        limit: usize,
        find: impl FnOnce() -> Option<usize>,
    ) -> Option<usize> {
        let Ok(width) = u16::try_from(header.len()) else {
            return find();
        };
        let kind = PayloadKind::Environment(delimiter, width);
        if let Some(end) = self.payload(header.end, limit, kind) {
            return Some(end);
        }
        let end = find()?;
        if end < limit
            && (delimiter == EnvironmentDelimiter::Literal
                || source.as_bytes()[end - 1] == b'\n'
                || memchr::memchr(b'\n', &source.as_bytes()[end..limit]).is_some())
        {
            self.save_payload(header.end, end, kind);
        }
        Some(end)
    }

    pub(super) fn remember_payload(
        &mut self,
        source: &str,
        start: usize,
        kind: PayloadKind,
        arguments: &[Range<usize>],
    ) {
        let PayloadKind::Braced(arity) = kind else {
            return;
        };
        if start < self.through || arguments.len() != usize::from(arity) {
            return;
        }
        let mut cursor = start;
        for argument in arguments {
            if argument.start != cursor
                || source.as_bytes().get(cursor) != Some(&b'{')
                || source.as_bytes().get(argument.end.saturating_sub(1)) != Some(&b'}')
            {
                return;
            }
            cursor = argument.end;
        }
        self.save_payload(start, cursor, kind);
    }

    pub(super) fn closed_operand(
        &mut self,
        start: usize,
        limit: usize,
        kind: PayloadKind,
        read: impl FnOnce() -> Option<usize>,
    ) -> Option<usize> {
        if let Some(finish) = self.payload(start, limit, kind) {
            return Some(finish);
        }
        let finish = read()?;
        if finish < limit {
            self.save_payload(start, finish, kind);
        }
        Some(finish)
    }

    pub(super) fn message(
        &mut self,
        source: &str,
        name: &str,
        command: Range<usize>,
        limit: usize,
        pending: bool,
        ranges: &mut Ranges,
    ) -> Option<(usize, bool)> {
        let slots = super::message_slots(name)?;
        if pending
            && command.end < self.through
            && let Ok(index) = self
                .runs
                .messages
                .binary_search_by_key(&command.start, |entry| entry.command.start as usize)
        {
            let saved = &self.runs.messages[index];
            let finish = saved.finish as usize;
            if saved.command.end as usize == command.end && finish < limit && finish <= self.through
            {
                let content = usize::from(saved.content.start)..usize::from(saved.content.end);
                ranges.extend(
                    self.runs.content[content]
                        .iter()
                        .map(|span| span.start as usize..span.end as usize),
                );
                self.reused += finish - command.end;
                self.hits += 1;
                return Some((finish, true));
            }
        }
        let message = super::read_message_slots(source, slots, command.end)?;
        let finish = message.arguments.last()?.end;
        let before = ranges.len();
        for argument in message.arguments {
            let content = if source.as_bytes()[argument.start] == b'{' {
                argument.start + 1..argument.end - 1
            } else {
                argument
            };
            if !content.is_empty() {
                ranges.push(content);
            }
        }
        if pending
            && message.complete
            && finish < limit
            && finish - command.end >= 64
            && self.sink.is_some()
            && command.start >= self.through
            && self.runs.messages.len() < VerifiedRuns::LIMIT
            && self.runs.content.len() + ranges[before..].len() <= 32768
            && let Ok(finish) = u32::try_from(finish)
        {
            let offset =
                |position| u32::try_from(position).expect("message fits the checked end offset");
            let index =
                |count| u16::try_from(count).expect("message cache holds at most 32768 spans");
            let start = index(self.runs.content.len());
            self.runs.content.extend(
                ranges[before..]
                    .iter()
                    .map(|span| offset(span.start)..offset(span.end)),
            );
            self.runs.messages.push(MessageOperand {
                command: offset(command.start)..offset(command.end),
                finish,
                content: start..index(self.runs.content.len()),
            });
        }
        Some((finish, message.complete))
    }

    pub(super) fn lookup<'source>(
        &mut self,
        source: &'source str,
        at: usize,
        limit: usize,
        mut valid: impl FnMut(usize) -> bool,
        mut unbound: impl FnMut(&'source str) -> bool,
    ) -> Option<usize> {
        let block = self.runs.blocks.get(self.next)?;
        let end = block.bytes.end as usize;
        if block.bytes.start as usize != at || end > limit || !valid(end) {
            return None;
        }
        let high = self
            .runs
            .high_names
            .get(self.next)
            .copied()
            .unwrap_or_default();
        for (offset, mut mask) in [(0, block.names), (u64::BITS, high)] {
            while mask != 0 {
                let name = self
                    .runs
                    .names
                    .get((offset + mask.trailing_zeros()) as usize)?;
                if !unbound(source.get(name.start as usize..name.end as usize)?) {
                    return None;
                }
                mask &= mask - 1;
            }
        }
        self.next += 1;
        self.reused += end - at;
        self.hits += 1;
        Some(end)
    }

    pub(super) fn recording(&self, at: usize) -> bool {
        self.sink.is_some()
            && at >= self.through
            && u32::try_from(at).is_ok()
            && self.runs.blocks.len() < VerifiedRuns::BLOCK_LIMIT
    }

    fn flush(&mut self) {
        for draft in self.parents.drain(..) {
            self.runs.push(&draft);
        }
        self.runs.push(&self.draft);
        self.draft = RunDraft::default();
    }

    pub(super) fn observe(&mut self, source: &str, span: Range<usize>, event: u8) {
        if self.draft.cursor != span.start {
            self.flush();
            self.draft.start = span.start;
        }
        match event {
            b'{' => {
                if self.parents.len() == 64 {
                    self.flush();
                    self.draft.start = span.start;
                }
                self.parents.push(std::mem::take(&mut self.draft));
                self.draft.start = span.start + 1;
            }
            b'}' => {
                if let Some(parent) = self.parents.pop() {
                    self.draft.start = parent.start;
                    self.draft.names |= parent.names;
                    self.draft.grouped = true;
                } else {
                    self.flush();
                    self.draft.start = span.start + 1;
                }
            }
            b'\\' => {
                let Some(symbol) = self.runs.symbol(source, span.start + 1..span.end) else {
                    self.flush();
                    return;
                };
                self.draft.names |= symbol;
            }
            _ => (),
        }
        self.draft.cursor = span.end;
    }

    pub(super) fn finish(mut self) {
        if let Some(sink) = self.sink.take() {
            self.flush();
            match sink {
                RunSink::Transaction(slot) => slot.set(self.runs),
                RunSink::Mapped(slot) => *slot = self.runs,
            }
        }
    }
}

struct PendingRead {
    command: Range<usize>,
    predecessor: usize,
    reason: &'static str,
    slots: Option<Box<SlotCursor>>,
}

#[derive(Clone)]
struct SlotCursor {
    origin: usize,
    next: usize,
    offset: usize,
    shape: Box<[u8]>,
    braced: bool,
}

pub(super) struct ReadBarrier<'a> {
    transaction: Option<&'a ReadTransaction>,
    operations: Vec<PendingRead>,
    prior: &'a [PendingRead],
    pub(super) predecessor: usize,
    pub(super) operand: OperandProof,
}

impl<'a> ReadBarrier<'a> {
    pub(super) fn begin(transaction: Option<&'a ReadTransaction>) -> Self {
        Self {
            transaction,
            operations: Vec::new(),
            prior: transaction.map_or(&[], |read| &read.previous.operations),
            predecessor: 0,
            operand: OperandProof::default(),
        }
    }

    pub(super) fn finish(self) {
        if let Some(transaction) = self.transaction {
            transaction.pending.set(self.operations);
        }
    }

    pub(super) fn recovery_point(&self) -> usize {
        self.prior.first().map_or(0, |read| read.predecessor)
    }

    pub(super) const fn needs_proof(&self, at: usize, end: usize) -> bool {
        self.operations.is_empty() || end.saturating_sub(at) <= 8192 && self.operations.len() < 64
    }

    pub(super) fn pending(&self) -> Option<(usize, &'static str)> {
        self.operations
            .first()
            .map(|read| (read.command.start, read.reason))
    }

    pub(super) fn latest(&self) -> Option<(usize, &'static str)> {
        self.operations
            .last()
            .map(|read| (read.command.start, read.reason))
    }

    pub(super) fn block(&mut self, command: Range<usize>, reason: &'static str) {
        let slots = if reason == "directive" {
            None
        } else {
            self.operand.slots.take()
        };
        self.operations.push(PendingRead {
            command,
            predecessor: self.predecessor,
            reason,
            slots,
        });
    }

    pub(super) fn current(&self, start: usize) -> bool {
        self.latest().is_some_and(|(at, _)| at == start)
    }

    pub(super) fn replay(&mut self, command: Range<usize>) -> bool {
        while self
            .prior
            .first()
            .is_some_and(|read| read.command.start < command.start)
        {
            self.prior = &self.prior[1..];
        }
        let previous = self.prior.first().filter(|read| read.command == command);
        self.operand.slots = previous.and_then(|read| read.slots.clone());
        previous.is_some()
    }

    pub(super) fn consumed(&mut self, start: usize, end: usize, limit: usize) {
        if let Some(read) = self.operations.last()
            && read.command.start == start
            && read.command.end <= end
            && end < limit
        {
            self.operations.pop();
        }
    }

    pub(super) fn redefinition(
        &mut self,
        source: &str,
        definition: Range<usize>,
        limit: usize,
        name: &str,
        config: &Config,
        bindings: &arguments::SignatureBindings,
    ) {
        let Some(read) = self.operations.last() else {
            return;
        };
        if read.command.start != definition.start
            || read.reason != "redefinition"
            || !bindings.signature_only(name)
            || config.syntax.commands.contains_key(name)
            || config.protect.commands.iter().any(|entry| entry == name)
            || config.syntax.conditions.iter().any(|entry| entry == name)
            || config.syntax.environment_aliases.contains_key(name)
        {
            return;
        }
        let mut start = super::skip_trivia(source, read.command.end);
        if source.as_bytes().get(start) == Some(&b'{') {
            start = super::skip_trivia(source, start + 1);
        }
        if let Some((target, end)) = super::command_at(source, start)
            && target == name
            && shadowable_reader(source, target, end)
        {
            self.consumed(definition.start, definition.end, limit);
        }
    }

    pub(super) fn invocation(
        &mut self,
        source: &str,
        start: usize,
        name: &str,
        signature: &super::xparse::Signature,
    ) {
        let Some(read) = self.operations.last_mut() else {
            return;
        };
        if read.command.start != start
            || read.reason != "binding"
            || !(super::declaration_ordinary_binding_name(name)
                || shadowable_reader(source, name, read.command.end))
            || arguments::fixed_reader_signature(name).is_some()
            || control_runs::ordinary_control(name)
        {
            return;
        }
        if let Some(reason) = signature_barrier(
            source,
            read.command.end,
            || signature.checkpoint_slots(),
            false,
            &mut read.slots,
        ) {
            read.reason = reason;
        } else {
            self.operations.pop();
        }
    }

    pub(super) fn environment(
        &mut self,
        source: &str,
        start: usize,
        finish: usize,
        signature: &super::xparse::Signature,
    ) {
        if let Some(read) = self.operations.last_mut()
            && read.command.start == start
            && read.reason == "environment"
            && signature_barrier(
                source,
                finish,
                || signature.checkpoint_slots(),
                false,
                &mut read.slots,
            )
            .is_none()
        {
            self.operations.pop();
        }
    }

    pub(super) fn scoped_header(&mut self, source: &str, start: usize, finish: usize, shape: &str) {
        if self.latest() == Some((start, "environment"))
            && (!shape.is_empty() || crate::trivia::skip(source, finish) < source.len())
            && shape.bytes().all(|slot| matches!(slot, b'm' | b'o'))
            && arguments::braced_read(source, finish, shape.bytes())
                .is_some_and(|read| !read.awaiting_optional)
        {
            self.operations.pop();
        }
    }
}

pub(super) fn shadowable_reader(source: &str, name: &str, end: usize) -> bool {
    !super::declaration_cross_segment_command(name)
        && !super::latex_macro_definition(name)
        && !super::primitive_condition(name)
        && !matches!(
            name,
            "verb" | "begin" | "end" | "string" | "noexpand" | "let"
        )
        && arguments::fixed_reader_signature(name).is_none()
        && !control_runs::ordinary_control(name)
        && crate::packages::scoped_environment_for_command(name).is_none()
        && crate::packages::command_signature(source, name, end)
            .is_some_and(|slots| slots.bytes().all(|slot| matches!(slot, b'm' | b'o')))
}

fn signature_barrier<Slots: Iterator<Item = u8>>(
    source: &str,
    end: usize,
    slots: impl Fn() -> Option<Slots>,
    braced: bool,
    progress: &mut Option<Box<SlotCursor>>,
) -> Option<&'static str> {
    let Some(shape) = slots() else {
        return Some("dynamic-signature");
    };
    let previous = progress.take().filter(|saved| {
        saved.origin == end
            && saved.braced == braced
            && saved.offset <= source.len()
            && slots().is_some_and(|current| current.eq(saved.shape.iter().copied()))
    });
    let (next, mut cursor) = previous.map_or((0, end), |saved| (saved.next, saved.offset));
    let mut resume = (next, cursor);
    for (next, slot) in shape.enumerate().skip(next) {
        if slot.is_ascii_whitespace() {
            continue;
        }
        let start = crate::trivia::skip(source, cursor);
        let finish = match slot {
            b'o' | b's' | b'd' | b'p' if start == source.len() => None,
            b's' => Some(if source.as_bytes()[start] == b'*' {
                start + 1
            } else {
                cursor
            }),
            b'o' => arguments::optional_bracket_end(source, start, cursor),
            b'd' | b'p' => {
                let (open, close) = if slot == b'd' {
                    (b'<', b'>')
                } else {
                    (b'(', b')')
                };
                if source.as_bytes()[start] == open {
                    super::balanced_end(source, start, open, close)
                } else {
                    Some(cursor)
                }
            }
            b'm' if braced => super::balanced_end(source, start, b'{', b'}'),
            b'm' => arguments::simple_mandatory_end(source, start, &[]),
            _ => return Some("dynamic-signature"),
        };
        let Some(finish) = finish else {
            let shape: Box<[u8]> = slots().expect("validated signature").collect();
            let optional = matches!(slot, b's' | b'o' | b'd' | b'p')
                && start == source.len()
                && (!braced || !shape[next..].contains(&b'm'));
            *progress = Some(Box::new(SlotCursor {
                origin: end,
                next: resume.0,
                offset: resume.1,
                shape,
                braced,
            }));
            return Some(if optional {
                "optional-lookahead"
            } else {
                "operand"
            });
        };
        cursor = finish;
        if finish < source.len()
            || slot != b'm'
            || braced
            || source.as_bytes().get(start) != Some(&b'\\')
        {
            resume = (next + 1, cursor);
        }
    }
    None
}

pub(super) struct DeclarationRead {
    pub(super) body: Option<Range<usize>>,
    pub(super) declaration: Option<super::ContextDeclaration>,
}

pub(super) fn option_handler(
    source: &str,
    name: &str,
    end: usize,
    context: &crate::packages::InvocationContext<'_>,
) -> Option<Range<usize>> {
    let header = match name {
        "DeclareDefaultOption" => "",
        "DeclareVoidOption" => "m",
        _ => return None,
    };
    if !context.has_package("kvoptions") {
        return None;
    }
    let start = crate::trivia::skip(source, arguments::braced_reader_end(source, end, header)?);
    let finish = super::balanced_end(source, start, b'{', b'}')?;
    Some(start + 1..finish - 1)
}

#[derive(Default)]
pub(super) struct OperandProof {
    reference: Option<Range<usize>>,
    list_labels: Vec<Range<usize>>,
    test: Option<Range<usize>>,
    slots: Option<Box<SlotCursor>>,
}

fn list_counter(name: &str) -> bool {
    matches!(
        name,
        "arabic*" | "roman*" | "Roman*" | "alph*" | "Alph*" | "fnsymbol*"
    )
}

impl OperandProof {
    pub(super) fn inside_label_domain(&self, pos: usize) -> bool {
        self.list_labels.last().is_some_and(|range| pos < range.end)
    }

    fn list_options(&mut self, source: &str, end: usize) {
        self.list_labels.clear();
        let Some(header) = arguments::braced_reader_end(source, end, "oo") else {
            return;
        };
        let open = crate::trivia::skip(source, header);
        let Some(close) = super::balanced_end(source, open, b'{', b'}') else {
            return;
        };
        let body = &source[open + 1..close - 1];
        if !body.contains('*')
            || body.contains(['%', '#', '^', '[', ']'])
            || body.match_indices('\\').any(|(at, _)| {
                super::command_at(body, at)
                    .is_none_or(|(name, _)| name != "color" && !list_counter(name))
            })
        {
            return;
        }
        let Some(parts) = crate::alignment::comma_parts(body) else {
            return;
        };
        let mut offset = open + 1;
        for part in parts {
            if let Some((key, value)) = part.split_once('=')
                && matches!(key.trim_ascii(), "label" | "ref" | "label*")
                && value.contains('*')
            {
                self.list_labels
                    .push(offset + key.len() + 1..offset + part.len());
            }
            offset += part.len() + 1;
        }
    }

    fn register(&mut self, source: &str, end: usize) -> bool {
        let start = crate::trivia::skip(source, end);
        let Some((name, finish)) = super::command_at(source, start) else {
            return false;
        };
        if !name
            .bytes()
            .all(|byte| byte.is_ascii_alphabetic() || byte == b'@')
            || name == "verb"
            || control_runs::ordinary_control(name)
            || arguments::fixed_reader_signature(name).is_some()
            || super::allocates_register(name)
            || !(super::declaration_ordinary_binding_name(name)
                || shadowable_reader(source, name, finish))
        {
            return false;
        }
        self.reference = Some(start..finish);
        true
    }

    pub(super) fn test_end(&self, start: usize) -> Option<usize> {
        self.test
            .as_ref()
            .filter(|span| span.start == start)
            .map(|span| span.end)
    }

    fn reference(&mut self, source: &str, end: usize) -> bool {
        let first = crate::trivia::skip(source, end);
        let grouped = source.as_bytes().get(first) == Some(&b'{');
        let start = if grouped {
            crate::trivia::skip(source, first + 1)
        } else {
            first
        };
        if let Some((target, finish)) = super::command_at(source, start)
            && target
                .bytes()
                .all(|byte| byte.is_ascii_alphabetic() || byte == b'@')
            && super::declaration_ordinary_binding_name(target)
            && (!grouped || source[crate::trivia::skip(source, finish)..].starts_with('}'))
        {
            self.reference = Some(start..finish);
            return true;
        }
        false
    }
}

fn declaration_barrier(
    source: &str,
    (start, name, end): (usize, &str, usize),
    base: &str,
    observed: &mut Option<DeclarationRead>,
    recorder: &mut RunRecorder<'_>,
) -> Option<&'static str> {
    let body = recorder.body(source, start, name, end);
    let read = observed.insert(DeclarationRead {
        body,
        declaration: None,
    });
    let Some(range) = &read.body else {
        return Some("declaration");
    };
    let target = if matches!(base, "def" | "gdef" | "edef" | "xdef")
        && let Some((target, _)) = super::command_at(source, super::skip_trivia(source, end))
    {
        target
    } else {
        read.declaration = super::context_macro_declaration_with_body(
            source,
            start,
            name,
            end,
            None,
            range.clone(),
        );
        let Some(declaration) = &read.declaration else {
            return Some("declaration");
        };
        &declaration.name
    };
    (!super::declaration_ordinary_binding_name(target)
        || matches!(target, "verb" | "begin" | "end" | "include" | "input")
        || control_runs::ordinary_control(target))
    .then_some("redefinition")
}

fn package_barrier(
    source: &str,
    name: &str,
    end: usize,
    context: &crate::packages::InvocationContext<'_>,
    literal_options: bool,
    operand: &mut OperandProof,
) -> Option<&'static str> {
    let signature = match name {
        "DeclareDefaultOption" | "DeclareVoidOption" if context.has_package("kvoptions") => {
            return Some("operand");
        }
        "DeclareStringOption" if context.has_package("kvoptions") => Some("omo"),
        "urlstyle" if context.has_package("url") => Some("m"),
        "reserveinserts" if context.has_package("etex") => Some("m"),
        "usetikzlibrary" if context.has_package("tikz") => Some("m"),
        "usepgflibrary" if context.has_package("pgf") || context.has_package("tikz") => Some("m"),
        _ => crate::packages::command_signature_in_context(source, name, end, context)
            .or_else(|| crate::packages::commands::declaration_signature(source, name, end))
            .or_else(|| {
                crate::packages::context_math_signature(name, context).map(|rule| rule.shape)
            })
            .or_else(|| crate::packages::math::command(name).map(|rule| rule.shape)),
    };
    let Some(signature) = signature else {
        return Some("unclassified");
    };
    if signature.contains(['d', 'p']) && super::xparse::extended(signature) {
        return Some("dynamic-signature");
    }
    let cursor = if name.ends_with('*') && signature.trim_start().starts_with('s') {
        end - 1
    } else {
        end
    };
    let reason = signature_barrier(
        source,
        cursor,
        || Some(signature.bytes()),
        false,
        &mut operand.slots,
    );
    if reason.is_none()
        && name == "setlist"
        && literal_options
        && signature == "oom"
        && context.has_package("enumitem")
    {
        operand.list_options(source, end);
    }
    if reason.is_none()
        && matches!(
            (name, signature),
            (
                "setlength" | "addtolength" | "settowidth" | "settoheight" | "settodepth",
                "mm"
            ) | ("ifundef" | "ifdef" | "ifdefvoid" | "ifdefempty", "mmm")
                | ("ifdefstring", "mmmm")
        )
    {
        operand.reference(source, end);
    }
    reason
}

pub(super) fn pending_read(
    source: &str,
    (config, context): (&Config, &crate::packages::InvocationContext<'_>),
    (start, name, end): (usize, &str, usize),
    (unbound, bindings, literal_options): (bool, &arguments::SignatureBindings, bool),
    observed: &mut Option<DeclarationRead>,
    operand: &mut OperandProof,
    recorder: &mut RunRecorder<'_>,
) -> Option<&'static str> {
    let base = name.trim_end_matches('*');
    if !unbound || config.syntax.commands.contains_key(base) {
        return Some("binding");
    }
    if config.protect.commands.iter().any(|key| key == base) {
        return (base != "verb" || super::inline_end(source, name, end).is_none())
            .then_some("literal");
    }
    if list_counter(name)
        && operand
            .list_labels
            .iter()
            .any(|label| label.contains(&start) && end <= label.end)
        && context.has_package("enumitem")
    {
        return None;
    }
    if operand.reference.as_ref() == Some(&(start..end)) {
        return None;
    }
    if super::allocates_register(name) {
        return (!operand.register(source, end)).then_some("operand");
    }
    if control_runs::ordinary_control(name) {
        return None;
    }
    if let Some(signature) = arguments::fixed_reader_signature(base) {
        return signature_barrier(
            source,
            end,
            || Some(signature.bytes()),
            true,
            &mut operand.slots,
        );
    }
    if super::latex_macro_definition(base) || matches!(base, "def" | "gdef" | "edef" | "xdef") {
        return declaration_barrier(source, (start, name, end), base, observed, recorder);
    }
    match base {
        "begin" | "end" => {
            let Some((environment, begin, finish)) = super::env_at(source, start) else {
                return Some("environment");
            };
            if !begin {
                return None;
            }
            if bindings.contains(true, environment) {
                return Some("environment");
            }
            if environment == "document" {
                return None;
            }
            if config
                .syntax
                .environment_arguments
                .contains_key(environment)
                || !crate::packages::math::display_environment(environment)
            {
                return Some("environment");
            }
            (crate::packages::math::alignat_environment(environment)
                && arguments::braced_reader_end(source, finish, "m").is_none())
            .then_some("environment-header")
        }
        "string" | "meaning" | "show" | "noexpand" | "detokenize" | "showtokens" | "newif"
        | "ifcase" | "ifvoid" | "ifhbox" | "ifvbox" | "ifeof" => {
            (!super::declaration_reader_complete(source, name, start, end)).then_some("operand")
        }
        "newlength" | "newsavebox" if name == base => {
            (!operand.reference(source, end)).then_some("operand")
        }
        "@ifnextchar" | "kernel@ifnextchar" => {
            let Some(test) = super::next_character_test_end(source, name, end) else {
                return Some("operand");
            };
            signature_barrier(
                source,
                test,
                || Some("mm".bytes()),
                false,
                &mut operand.slots,
            )
        }
        "ifx" | "ifdefined" | "ifprimitive" | "if" | "ifcat" | "ifcsname" | "ifnum" | "ifdim"
        | "ifabsnum" | "ifabsdim" | "ifpdfabsnum" | "ifpdfabsdim" | "ifodd" => {
            operand.test = super::primitive_test_end(source, name, end).map(|finish| start..finish);
            operand.test.is_none().then_some("operand")
        }
        _ if super::conditions::package_condition(name) => None,
        "begingroup" | "endgroup" | "bgroup" | "egroup" | "makeatletter" | "makeatother"
        | "iftrue" | "iffalse" | "ifvmode" | "ifhmode" | "ifmmode" | "ifinner" | "ifincsname"
        | "else" | "fi" | "or" | "relax" => None,
        _ => package_barrier(source, name, end, context, literal_options, operand),
    }
}
