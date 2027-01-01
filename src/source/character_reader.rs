use crate::config::EngineProfile;
use crate::source_model::SourceModel;
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::{Arc, LazyLock};

pub static CARETS: LazyLock<memchr::memmem::Finder<'static>> =
    LazyLock::new(|| memchr::memmem::Finder::new(b"^^"));
pub static CATCODE: LazyLock<memchr::memmem::Finder<'static>> =
    LazyLock::new(|| memchr::memmem::Finder::new(br"\catcode"));
static ENDLINE_CHAR: LazyLock<memchr::memmem::Finder<'static>> =
    LazyLock::new(|| memchr::memmem::Finder::new(br"\endlinechar"));

pub fn physical_line_end(source: &str, start: usize) -> usize {
    let bytes = source.as_bytes();
    memchr::memchr2(b'\n', b'\r', &bytes[start..]).map_or(source.len(), |offset| {
        let at = start + offset;
        at + 1 + usize::from(bytes[at..].starts_with(b"\r\n"))
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
enum Assignment {
    Marker(u8, bool),
    Endline(Option<u8>),
}

impl Assignment {
    fn parse(source: &str, command: &str, end: usize) -> Option<(Self, usize)> {
        match command {
            "catcode" => {
                let (character, code, finish) =
                    crate::syntax::literal_catcode_assignment(source, end, false)?;
                let byte = u8::try_from(character).ok()?;
                if !byte.is_ascii_punctuation()
                    || !matches!(code, 7 | 12)
                    || !(byte == b'^' || crate::syntax::default_catcode(character) == 12)
                {
                    return None;
                }
                Some((Self::Marker(byte, code == 7), finish))
            }
            "endlinechar" => {
                let start = crate::syntax::skip_trivia(source, end);
                let number = start + usize::from(source.as_bytes().get(start) == Some(&b'='));
                let (code, finish) = crate::syntax::endline_value(source, number)?;
                Some((Self::Endline(code), finish))
            }
            _ => None,
        }
    }

    const fn apply(self, state: &mut CharacterState) {
        match self {
            Self::Marker(byte, active) => state.set(byte, active),
            Self::Endline(code) => {
                state.endline = code;
                state.uncertain_endline = false;
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
enum Binding {
    Literal {
        assignment: Assignment,
        terminated: bool,
    },
    Uncertain {
        markers: u32,
        endline: bool,
    },
    Inactive,
}

impl Binding {
    const fn effects(self) -> (u32, bool) {
        match self {
            Self::Literal {
                assignment: Assignment::Marker(byte, _),
                ..
            } => (CharacterState::mask(byte), false),
            Self::Literal {
                assignment: Assignment::Endline(_),
                ..
            } => (0, true),
            Self::Uncertain { markers, endline } => (markers, endline),
            Self::Inactive => (0, false),
        }
    }

    fn merge(self, other: Self) -> Self {
        if self == other {
            return self;
        }
        let (left, first) = self.effects();
        let (right, second) = other.effects();
        Self::Uncertain {
            markers: left | right,
            endline: first || second,
        }
    }

    fn apply(self, state: &mut CharacterState, source: &str, end: usize) {
        match self {
            Self::Literal {
                assignment,
                terminated,
            } => {
                if terminated
                    || crate::syntax::command_at(source, crate::syntax::skip_trivia(source, end))
                        .is_some_and(|(following, _)| following == "relax")
                {
                    assignment.apply(state);
                } else {
                    let mut next = state.clone();
                    assignment.apply(&mut next);
                    state.join(&next);
                }
            }
            Self::Uncertain { markers, endline } => state.invalidate(markers, endline),
            Self::Inactive => {}
        }
    }
}

type Bindings = BTreeMap<Box<str>, Binding>;

#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct CharacterState {
    bindings: Option<Arc<Bindings>>,
    markers: u32,
    uncertain: u32,
    endline: Option<u8>,
    uncertain_endline: bool,
}

impl Default for CharacterState {
    fn default() -> Self {
        Self {
            bindings: None,
            markers: Self::mask(b'^'),
            uncertain: 0,
            endline: Some(13),
            uncertain_endline: false,
        }
    }
}

impl CharacterState {
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn is_default(&self) -> bool {
        self.markers == Self::mask(b'^') && self.endline == Some(13) && !self.unresolved()
    }

    pub(crate) const fn has_bindings(&self) -> bool {
        self.bindings.is_some()
    }

    fn binding(&self, name: &str) -> Option<Binding> {
        self.bindings.as_ref()?.get(name).copied()
    }

    fn bind(&mut self, name: &str, value: Binding) {
        if self.binding(name) != Some(value) {
            Arc::make_mut(self.bindings.get_or_insert_default()).insert(name.into(), value);
        }
    }

    const fn invalidate(&mut self, markers: u32, endline: bool) {
        self.uncertain |= markers;
        self.markers &= !markers;
        if endline {
            self.endline = None;
            self.uncertain_endline = true;
        }
    }

    pub(crate) const fn mask(byte: u8) -> u32 {
        let index = match byte {
            b'!'..=b'/' => byte - b'!',
            b':'..=b'@' => byte - b':' + 15,
            b'['..=b'`' => byte - b'[' + 22,
            b'{'..=b'~' => byte - b'{' + 28,
            _ => return 0,
        };
        1 << index
    }

    const fn enabled(&self, byte: u8) -> bool {
        self.markers & Self::mask(byte) != 0
    }

    pub(crate) fn join(&mut self, other: &Self) {
        self.invalidate(
            other.uncertain | (self.markers ^ other.markers),
            self.endline != other.endline || other.uncertain_endline,
        );
        if self.bindings == other.bindings {
            return;
        }
        let values = Arc::make_mut(self.bindings.get_or_insert_default());
        for (name, value) in values.iter_mut() {
            *value = value.merge(other.binding(name).unwrap_or(Binding::Inactive));
        }
        if let Some(incoming) = &other.bindings {
            for (name, value) in incoming.iter() {
                if !values.contains_key(name) {
                    values.insert(name.clone(), value.merge(Binding::Inactive));
                }
            }
        }
    }

    fn unknown_assignments(&mut self, source: &str) {
        if self.has_bindings() {
            for offset in memchr::memchr_iter(b'\\', source.as_bytes()) {
                if let Some((name, _)) = crate::syntax::command_at(source, offset)
                    && let Some(effect) = self.binding(name)
                {
                    let (markers, endline) = effect.effects();
                    self.invalidate(markers, endline);
                    self.bind(name, effect.merge(Binding::Inactive));
                }
            }
        }
        self.invalidate(
            Self::assignment_mask(source, Some(self)),
            ENDLINE_CHAR.find(source.as_bytes()).is_some(),
        );
    }

    fn saved_catcode_target(source: &str, operand: usize) -> Option<i64> {
        let start = crate::syntax::skip_trivia(source, operand);
        let target = source[start..].strip_prefix(r"`\noexpand")?;
        let literal = target.strip_prefix('\\')?;
        let end = if literal.starts_with("^^") {
            read_sequence(literal, 0, literal.len(), EngineProfile::Common, || None)
                .ok()?
                .1
        } else {
            literal.chars().next()?.len_utf8()
        };
        let (symbol, rest) = target.split_at(1 + end);
        let original = rest.strip_prefix(r"\the\catcode")?;
        original.strip_prefix('`')?.strip_prefix(symbol)?;
        crate::syntax::catcode_target(original, 0)
    }

    fn assignment_mask(source: &str, current: Option<&Self>) -> u32 {
        let mut mask = 0;
        for at in CATCODE.find_iter(source.as_bytes()) {
            let operand = at + CATCODE.needle().len();
            if source
                .as_bytes()
                .get(operand)
                .is_some_and(u8::is_ascii_alphabetic)
            {
                continue;
            }
            let Some(value) = crate::syntax::catcode_target(source, operand)
                .or_else(|| Self::saved_catcode_target(source, operand))
            else {
                return u32::MAX;
            };
            if let Ok(marker) = u8::try_from(value)
                && marker.is_ascii_punctuation()
                && (marker == b'^' || crate::syntax::default_catcode(u32::from(marker)) == 12)
                && current.is_none_or(|state| {
                    crate::syntax::literal_catcode_assignment(source, operand, false)
                        .is_none_or(|(_, code, _)| (code == 7) != state.enabled(marker))
                })
            {
                mask |= Self::mask(marker);
            }
        }
        mask
    }

    fn custom_candidates(&self) -> u32 {
        let mut markers = self.markers | self.uncertain;
        if let Some(bindings) = &self.bindings {
            for value in bindings.values() {
                markers |= value.effects().0;
            }
        }
        markers & !Self::mask(b'^')
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn possible_sequence(&self, source: &str) -> bool {
        CARETS.find(source.as_bytes()).is_some() || self.custom_sequence(source)
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn custom_sequence(&self, source: &str) -> bool {
        marker_pair(self.custom_candidates(), source.as_bytes())
    }

    pub(crate) fn imported_sequence<'a>(
        states: impl Iterator<Item = &'a Self>,
        source: &str,
    ) -> bool {
        let candidates = states.fold(0, |mask, state| mask | state.custom_candidates());
        candidates != 0
            && (CARETS.find(source.as_bytes()).is_some()
                || marker_pair(candidates, source.as_bytes()))
    }

    const fn unresolved(&self) -> bool {
        self.uncertain != 0 || self.uncertain_endline
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn may_change_reading(source: &str) -> bool {
        CARETS.find(source.as_bytes()).is_some()
            || source.as_bytes().windows(2).any(|pair| {
                pair[0] == pair[1]
                    && pair[0].is_ascii_punctuation()
                    && crate::syntax::default_catcode(u32::from(pair[0])) == 12
            })
    }

    const fn set(&mut self, byte: u8, active: bool) {
        let mask = Self::mask(byte);
        self.uncertain &= !mask;
        if active {
            self.markers |= mask;
        } else {
            self.markers &= !mask;
        }
    }

    fn assignment(&mut self, source: &str, command: &str, end: usize) -> Option<usize> {
        let (assignment, finish) = Assignment::parse(source, command, end)?;
        assignment.apply(self);
        Some(finish)
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn observe_setup(&mut self, source: &str) -> bool {
        if !self.has_bindings() && !CharacterScopes::has_assignment(source) {
            return true;
        }
        let mut scopes = CharacterScopes::default();
        let mut state = self.clone();
        if scopes.walk(&mut state, source, |_, _| {}) && scopes.balanced() {
            *self = state;
            return true;
        }
        false
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn observe_file(&mut self, source: &str) {
        if !self.observe_setup(source) {
            self.unknown_assignments(source);
        }
    }
}

pub fn marker_pair(mask: u32, bytes: &[u8]) -> bool {
    if mask == 0 {
        return false;
    }
    if mask.is_power_of_two() {
        let index = u8::try_from(mask.trailing_zeros()).expect("single bit in a 32-bit mask");
        let byte = match index {
            0..=14 => b'!' + index,
            15..=21 => b':' + (index - 15),
            22..=27 => b'[' + (index - 22),
            _ => b'{' + (index - 28),
        };
        return memchr::memmem::find(bytes, &[byte, byte]).is_some();
    }
    bytes
        .windows(2)
        .any(|pair| pair[0] == pair[1] && mask & CharacterState::mask(pair[0]) != 0)
}

#[derive(Clone)]
struct Branch {
    entry: CharacterState,
    outcome: Option<bool>,
    first: Option<CharacterState>,
    depth: usize,
}

#[derive(Clone, Default)]
pub struct CharacterScopes {
    stack: Vec<(CharacterState, std::borrow::Cow<'static, str>)>,
    branches: Vec<Branch>,
}

impl CharacterScopes {
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    const fn balanced(&self) -> bool {
        self.stack.is_empty() && self.branches.is_empty()
    }

    fn close(&mut self, state: &mut CharacterState, name: &str) -> bool {
        let Some((outer, expected)) = self.stack.pop() else {
            return false;
        };
        if expected != name {
            return false;
        }
        *state = outer;
        true
    }

    fn definition(
        state: &mut CharacterState,
        source: &str,
        name: &str,
        end: usize,
    ) -> Option<usize> {
        let (body, finish) = crate::syntax::macro_body_parts(source, name, end)?;
        let target = crate::syntax::skip_trivia(source, end);
        let braced = source.as_bytes().get(target) == Some(&b'{');
        let (control, after) = crate::syntax::command_at(source, target + usize::from(braced))?;
        let bare = after + usize::from(braced);
        let payload = source
            .get(body.clone())?
            .strip_prefix('{')?
            .strip_suffix('}')?
            .trim_start();
        let plain = crate::syntax::skip_trivia(source, bare) == body.start;
        if plain
            && let Some((command, at)) = crate::syntax::command_at(payload, 0)
            && let Some((assignment, stop)) = Assignment::parse(payload, command, at)
            && matches!(payload[stop..].trim(), "" | r"\relax")
        {
            let terminated =
                payload.ends_with(char::is_whitespace) || payload[stop..].trim() == r"\relax";
            state.bind(
                control,
                Binding::Literal {
                    assignment,
                    terminated,
                },
            );
        } else {
            let markers = CharacterState::assignment_mask(payload, None);
            let endline = ENDLINE_CHAR.find(payload.as_bytes()).is_some();
            if markers != 0 || endline {
                state.bind(control, Binding::Uncertain { markers, endline });
            } else if state.binding(control).is_some() {
                state.bind(control, Binding::Inactive);
            }
        }
        Some(finish)
    }

    pub(crate) fn has_assignment(source: &str) -> bool {
        CATCODE.find(source.as_bytes()).is_some() || ENDLINE_CHAR.find(source.as_bytes()).is_some()
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn advance(&mut self, state: &mut CharacterState, source: &str) {
        let mut next = state.clone();
        let mut scopes = self.clone();
        if scopes.walk(&mut next, source, |_, _| {}) {
            *self = scopes;
            *state = next;
        } else {
            state.join(&next);
            state.unknown_assignments(source);
        }
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn finish(&mut self, state: &mut CharacterState, tail: &str) {
        self.advance(state, tail);
        if let Some((outer, _)) = self.stack.first() {
            state.join(outer);
        }
        for branch in &self.branches {
            state.join(&branch.entry);
        }
    }

    fn open_branch(
        &mut self,
        state: &CharacterState,
        source: &str,
        name: &str,
        mut cursor: usize,
    ) -> Option<usize> {
        let outcome = match name {
            "iftrue" => Some(true),
            "iffalse" => Some(false),
            _ => None,
        };
        if matches!(name, "ifdefined" | "ifx" | "if") {
            for _ in 0..if name == "ifdefined" { 1 } else { 2 } {
                cursor = crate::syntax::skip_trivia(source, cursor);
                if let Some((_, finish)) = crate::syntax::command_at(source, cursor) {
                    cursor = finish;
                } else if cursor < source.len() {
                    cursor = source.ceil_char_boundary(cursor + 1);
                } else {
                    return None;
                }
            }
        }
        self.branches.push(Branch {
            entry: state.clone(),
            outcome,
            first: None,
            depth: self.stack.len(),
        });
        Some(cursor)
    }

    fn finish_branch(&mut self, state: &mut CharacterState, name: &str) -> bool {
        let Some(mut branch) = self.branches.pop() else {
            return false;
        };
        if branch.depth != self.stack.len() {
            return false;
        }
        if name == "else" {
            if branch.first.is_some() {
                return false;
            }
            branch.first = Some(std::mem::replace(state, branch.entry.clone()));
            self.branches.push(branch);
        } else {
            let (mut first, second) = match branch.first {
                Some(first) => (first, state.clone()),
                None => (state.clone(), branch.entry),
            };
            *state = match branch.outcome {
                Some(true) => first,
                Some(false) => second,
                None => {
                    first.join(&second);
                    first
                }
            };
        }
        true
    }

    fn environment(
        &mut self,
        state: &mut CharacterState,
        source: &str,
        start: usize,
    ) -> Option<(usize, bool)> {
        let (environment, open, finish) = crate::syntax::env_at(source, start)?;
        if open && matches!(environment, "verbatim" | "verbatim*") {
            let close = format!("\\end{{{environment}}}");
            let offset = source[finish..].find(&close)?;
            return Some((finish + offset + close.len(), false));
        }
        if environment.is_empty()
            || !environment
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"*@.-_".contains(&byte))
        {
            return None;
        }
        if open {
            let close = match environment {
                "document" => "document".into(),
                "itemize" => "itemize".into(),
                "enumerate" => "enumerate".into(),
                "description" => "description".into(),
                _ => std::borrow::Cow::Owned(environment.to_owned()),
            };
            self.stack.push((state.clone(), close));
            return Some((finish, false));
        }
        self.close(state, environment).then_some((finish, true))
    }

    fn argument_end(source: &str, name: &str, end: usize) -> Option<usize> {
        let mut open = crate::syntax::skip_trivia(source, end);
        if matches!(name, "documentclass" | "usepackage")
            && source.as_bytes().get(open) == Some(&b'[')
        {
            let after = crate::syntax::balanced_end(source, open, b'[', b']')?;
            open = crate::syntax::skip_trivia(source, after);
        }
        if source.as_bytes().get(open) != Some(&b'{') {
            return None;
        }
        let finish = crate::syntax::balanced_end(source, open, b'{', b'}')?;
        if matches!(name, "textbf" | "textit" | "texttt" | "emph")
            && source[open..finish].contains('\\')
        {
            return None;
        }
        Some(finish)
    }

    fn walk(
        &mut self,
        state: &mut CharacterState,
        source: &str,
        mut changed: impl FnMut(usize, CharacterState),
    ) -> bool {
        let mut cursor = 0;
        while let Some(byte) = source.as_bytes().get(cursor) {
            let (name, end) = match byte {
                b'%' => {
                    cursor = physical_line_end(source, cursor);
                    continue;
                }
                b'{' => ("{", cursor + 1),
                b'}' => ("}", cursor + 1),
                b'\\' => {
                    let Some(control) = crate::syntax::command_at(source, cursor) else {
                        return false;
                    };
                    if matches!(control.0, "{" | "}") {
                        cursor = control.1;
                        continue;
                    }
                    control
                }
                _ => {
                    let tail = &source.as_bytes()[cursor..];
                    let limit = memchr::memchr3(b'\\', b'{', b'}', tail).unwrap_or(tail.len());
                    cursor += memchr::memchr(b'%', &tail[..limit]).unwrap_or(limit);
                    continue;
                }
            };
            let start = cursor;
            cursor = end;
            match name {
                "iftrue" | "iffalse" | "ifdefined" | "ifx" | "ifnum" | "ifdim" | "ifodd"
                | "ifmmode" | "ifhmode" | "ifvmode" | "if" => {
                    let Some(finish) = self.open_branch(state, source, name, end) else {
                        return false;
                    };
                    cursor = finish;
                    continue;
                }
                "else" | "fi" => {
                    if !self.finish_branch(state, name) {
                        return false;
                    }
                }
                "def" | "newcommand" | "renewcommand" | "newcommand*" | "renewcommand*" => {
                    let Some(finish) = Self::definition(state, source, name, end) else {
                        return false;
                    };
                    cursor = finish;
                    continue;
                }
                "relax" | "item" | "par" | "noindent" | "%" | "&" | "#" | "_" | "$" => continue,
                "begin" | "end" => {
                    let Some((finish, restored)) = self.environment(state, source, start) else {
                        return false;
                    };
                    cursor = finish;
                    if !restored {
                        continue;
                    }
                }
                "{" | "begingroup" => {
                    let close = if name == "{" { "}" } else { "endgroup" };
                    self.stack.push((state.clone(), close.into()));
                    continue;
                }
                "}" | "endgroup" => {
                    if !self.close(state, name) {
                        return false;
                    }
                }
                "input" | "include" | "documentclass" | "usepackage" | "textbf" | "textit"
                | "texttt" | "emph" => {
                    let Some(finish) = Self::argument_end(source, name, end) else {
                        return false;
                    };
                    cursor = finish;
                    continue;
                }
                "verb" | "verb*" => {
                    let Some(finish) = crate::syntax::inline_end(source, name, end) else {
                        return false;
                    };
                    cursor = finish;
                    continue;
                }
                _ => {
                    if let Some(binding) = state.binding(name) {
                        binding.apply(state, source, end);
                    } else if let Some(finish) = state.assignment(source, name, end) {
                        cursor = finish;
                    } else {
                        return false;
                    }
                }
            }
            changed(cursor, state.clone());
        }
        true
    }
}

#[derive(Debug)]
pub(super) struct CharacterMap {
    pub(super) literals: Vec<Range<usize>>,
    pub(super) markers: Vec<Range<usize>>,
    pub(super) unresolved: Vec<Range<usize>>,
    endlines: Endline,
}

impl CharacterMap {
    pub(super) fn resolve(source: &str, syntax: &crate::config::SyntaxConfig) -> Option<Self> {
        let mut events = syntax
            .verb_reader_events
            .iter()
            .filter_map(|event| event.characters.as_deref().map(|state| (event, state)))
            .peekable();
        events.peek()?;
        let positions = std::cell::OnceCell::new();
        let mut map = Self {
            literals: Vec::new(),
            markers: Vec::new(),
            unresolved: Vec::new(),
            endlines: Endline::default(),
        };
        let mut state = CharacterState::default();
        let mut scopes = CharacterScopes::default();
        let mut cursor = 0;
        for (event, next) in events {
            let Some(at) = SourceModel::import_offset(
                source,
                event.at,
                event.loader.as_ref(),
                event
                    .loader
                    .as_ref()
                    .map(|_| positions.get_or_init(|| SourceModel::loader_positions(source, None))),
            )
            .filter(|&at| cursor <= at && source.is_char_boundary(at)) else {
                if cursor < source.len() {
                    map.literals.push(cursor..source.len());
                    map.unresolved.push(cursor..source.len());
                }
                return Some(map);
            };
            map.segment(source, cursor..at, state, &mut scopes);
            cursor = at;
            state = next.clone();
        }
        map.segment(source, cursor..source.len(), state, &mut scopes);
        Some(map)
    }

    fn segment(
        &mut self,
        source: &str,
        range: Range<usize>,
        mut state: CharacterState,
        scopes: &mut CharacterScopes,
    ) {
        let mut cursor = range.start;
        let mut current = state.clone();
        let complete = scopes.walk(&mut state, &source[range.clone()], |end, next| {
            if next == current {
                return;
            }
            let finish = range.start + end;
            self.append(source, cursor..finish, &current, true);
            current = next;
            cursor = finish;
        });
        if !complete {
            current.unknown_assignments(&source[cursor..range.end]);
        }
        self.append(source, cursor..range.end, &current, complete);
    }

    fn append(
        &mut self,
        source: &str,
        range: Range<usize>,
        state: &CharacterState,
        verified: bool,
    ) {
        if range.is_empty() {
            return;
        }
        let segment = &source[range.clone()];
        if state.unresolved() {
            let mut through = range.start;
            for (offset, pair) in segment.as_bytes().windows(2).enumerate() {
                let at = range.start + offset;
                if at < through
                    || pair[0] != pair[1]
                    || !(state.uncertain & CharacterState::mask(pair[0]) != 0
                        || state.uncertain_endline && state.enabled(pair[0]))
                {
                    continue;
                }
                let start = memchr::memrchr2(b'\r', b'\n', &source.as_bytes()[..at])
                    .map_or(0, |pos| pos + 1);
                through = physical_line_end(source, at);
                self.unresolved.push(start..through);
            }
        }
        let end = (!verified)
            .then(|| segment.find(r"\catcode"))
            .flatten()
            .map_or(range.end, |at| range.start + at);
        if !state.enabled(b'^') {
            self.literals.push(range.clone());
        }
        if state.markers & !CharacterState::mask(b'^') != 0 {
            for (offset, pair) in source.as_bytes()[range.start..end].windows(2).enumerate() {
                if pair[0] == pair[1] && pair[0] != b'^' && state.enabled(pair[0]) {
                    self.markers.push(range.start + offset..end);
                }
            }
        }
        self.endlines.record(source, range.start, state.endline);
        if !verified && let Some(at) = segment.find(r"\endlinechar") {
            self.endlines.record(source, range.start + at, None);
        }
    }

    pub(super) fn endline(&self, at: usize) -> Option<u8> {
        self.endlines.at(at)
    }
}

impl EngineProfile {
    pub(crate) fn resolve(self, source: &str) -> Self {
        if self != Self::Auto {
            return self;
        }
        for line in source.trim_start_matches('\u{feff}').lines() {
            let line = line.trim_start();
            if line.is_empty() {
                continue;
            }
            let Some(comment) = line.strip_prefix('%') else {
                break;
            };
            let Some((key, value)) = comment
                .trim_start()
                .strip_prefix('!')
                .and_then(|text| text.split_once('='))
            else {
                continue;
            };
            let mut words = key.split_ascii_whitespace();
            if !words
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case("tex"))
                || !words
                    .next()
                    .is_some_and(|name| name.eq_ignore_ascii_case("program"))
                || words.next().is_some()
            {
                continue;
            }
            return match value.trim().to_ascii_lowercase().as_str() {
                "pdftex" | "pdflatex" => Self::PdfTeX,
                "xetex" | "xelatex" => Self::XeTeX,
                "luatex" | "lualatex" | "luahbtex" => Self::LuaTeX,
                _ => Self::Common,
            };
        }
        Self::Common
    }
}

#[derive(Default, Debug)]
pub(super) struct Endline {
    changes: Vec<(usize, Option<u8>)>,
}

impl Endline {
    pub(super) fn new(source: &str) -> Self {
        let mut result = Self::default();
        if ENDLINE_CHAR.find(source.as_bytes()).is_none() {
            return result;
        }
        let mut state = CharacterState::default();
        let mut through = 0;
        let complete = CharacterScopes::default().walk(&mut state, source, |end, current| {
            through = end;
            result.record(source, end, current.endline);
        });
        if !complete && let Some(at) = source[through..].find(r"\endlinechar") {
            result.record(source, through + at, None);
        }
        result
    }

    fn record(&mut self, source: &str, at: usize, value: Option<u8>) {
        if let Some((start, previous)) = self.changes.last_mut() {
            if *start > at {
                *previous = value;
                return;
            }
            if *previous == value {
                return;
            }
        } else if value == Some(13) {
            return;
        }
        let start = if at == 0 {
            0
        } else {
            physical_line_end(source, at)
        };
        self.changes.push((start, value));
    }

    pub(super) fn at(&self, position: usize) -> Option<u8> {
        let index = self
            .changes
            .partition_point(|(start, _)| *start <= position);
        self.changes[..index]
            .last()
            .map_or(Some(13), |change| change.1)
    }
}

fn hexadecimal(digits: &[u8]) -> Option<u32> {
    digits.iter().try_fold(0, |value, byte| {
        let digit = match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'f' => byte - b'a' + 10,
            _ => return None,
        };
        Some(value * 16 + u32::from(digit))
    })
}

pub fn read_sequence(
    source: &str,
    start: usize,
    limit: usize,
    engine: EngineProfile,
    endline: impl FnOnce() -> Option<u8>,
) -> Result<(char, usize), usize> {
    let bytes = &source.as_bytes()[..limit];
    let marker = bytes[start];
    let mut cursor = start + 1;
    loop {
        let tail = &bytes[cursor..];
        if tail.first() != Some(&marker) {
            return Ok((char::from(marker), cursor));
        }
        let mut width = 2;
        if tail.get(1) == Some(&marker) && engine != EngineProfile::PdfTeX {
            let count = 1 + tail
                .iter()
                .take(if engine == EngineProfile::XeTeX {
                    6
                } else {
                    tail.len()
                })
                .take_while(|&&byte| byte == marker)
                .count();
            match engine {
                EngineProfile::XeTeX if count <= 6 => width = count,
                EngineProfile::LuaTeX if count >= 4 => width = count,
                EngineProfile::Common | EngineProfile::Auto
                    if count >= 4 || tail.get(2..5).and_then(hexadecimal).is_some() =>
                {
                    return Err(cursor + count - 1);
                }
                _ => {}
            }
        }
        let first = cursor + width - 1;
        let wide = width > 2;
        let digits = if width <= 6 && !(engine == EngineProfile::LuaTeX && width == 5) {
            bytes.get(first..first + width).and_then(hexadecimal)
        } else {
            None
        };
        let value = if let Some(code) = digits {
            cursor = first + width;
            if !wide
                && code > 127
                && !matches!(engine, EngineProfile::XeTeX | EngineProfile::LuaTeX)
            {
                return Err(cursor);
            }
            char::from_u32(code).ok_or(cursor)?
        } else if wide && engine == EngineProfile::LuaTeX {
            return Err(first);
        } else {
            cursor += 1;
            let mut after_spaces = cursor;
            while bytes.get(after_spaces) == Some(&b' ') {
                after_spaces += 1;
            }
            let code = if matches!(bytes.get(after_spaces), Some(b'\n' | b'\r'))
                || after_spaces == source.len()
            {
                let code = endline().ok_or(after_spaces)?;
                cursor = after_spaces;
                if bytes.get(cursor) == Some(&b'\r') {
                    cursor += 1;
                }
                if bytes.get(cursor) == Some(&b'\n') {
                    cursor += 1;
                }
                return Ok((char::from(code ^ 64), cursor));
            } else {
                let byte = *bytes
                    .get(cursor)
                    .filter(|byte| byte.is_ascii())
                    .ok_or(cursor)?;
                cursor += 1;
                byte
            };
            char::from(code ^ 64)
        };
        if value != char::from(marker) {
            return Ok((value, cursor));
        }
    }
}
