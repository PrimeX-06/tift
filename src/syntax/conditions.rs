//! Scoped conditional meanings, numeric operands and inactive-branch
//! boundaries.

use super::reader_state::BindingPages;
use std::ops::Range;

use crate::Config;
use crate::syntax::{self, CompiledSyntax, TokenKind};

/// Engine and output switches supplied by iftex and its compatibility packages.
/// Their truth values depend on the TeX run and remain unknown to source
/// layout.
pub(super) fn package_condition(name: &str) -> bool {
    matches!(
        name,
        "ifpdf"
            | "ifxetex"
            | "ifluatex"
            | "pgfutil@ifluatex"
            | "ifpdftex"
            | "ifptex"
            | "ifuptex"
            | "ifptexng"
            | "ifvtex"
            | "ifvtexdvi"
            | "ifvtexpdf"
            | "ifvtexps"
            | "ifaleph"
            | "iftex"
            | "ifXeTeX"
            | "ifLuaTeX"
            | "ifPDFTeX"
            | "ifpTeX"
            | "ifupTeX"
            | "ifpTeXng"
            | "ifVTeX"
            | "ifAleph"
            | "ifluahbtex"
            | "ifLuaHBTeX"
            | "ifhint"
            | "ifHINT"
            | "ifetex"
            | "ifeTeX"
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ConditionalMeaning {
    True,
    False,
    Case,
    Other,
    Else,
    Or,
    Fi,
    Unless,
    Ordinary,
}

#[derive(Clone, Default)]
pub(super) struct ConditionalBindings {
    scopes: Vec<ConditionalBindingScope>,
    names: crate::name_filter::NameFilter,
    depth: usize,
    global: bool,
}

#[derive(Clone)]
struct ConditionalBindingScope {
    depth: usize,
    values: BindingPages<ConditionalBinding>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConditionalBinding {
    Meaning(ConditionalMeaning),
    Switch,
}

pub fn switch_name(name: &str) -> bool {
    name.strip_prefix("if").is_some_and(|stem| {
        !stem.is_empty()
            && stem.len() <= 128
            && stem
                .bytes()
                .all(|byte| byte.is_ascii_alphabetic() || byte == b'@')
            && !syntax::builtin_condition_command(name)
    })
}

impl ConditionalBindings {
    pub(super) const fn has_global_prefix(&self) -> bool {
        self.global
    }

    pub(super) fn meaning(&self, name: &str, config: &Config) -> ConditionalMeaning {
        let name = canonical_condition_control(name);
        match self.binding(name) {
            Some((ConditionalBinding::Meaning(meaning), _)) => meaning,
            Some((ConditionalBinding::Switch, _)) => ConditionalMeaning::Other,
            None => Self::builtin_meaning(name, config),
        }
    }

    fn binding(&self, name: &str) -> Option<(ConditionalBinding, usize)> {
        if !self.names.may_contain(name) {
            return None;
        }
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.values.get(name).map(|value| (*value, scope.depth)))
    }

    fn builtin_meaning(name: &str, config: &Config) -> ConditionalMeaning {
        match name {
            "iffalse" | "if_false:" => ConditionalMeaning::False,
            "iftrue" | "if_true:" => ConditionalMeaning::True,
            "ifcase" | "if_case:w" => ConditionalMeaning::Case,
            "else" => ConditionalMeaning::Else,
            "or" => ConditionalMeaning::Or,
            "fi" => ConditionalMeaning::Fi,
            "unless" => ConditionalMeaning::Unless,
            _ if syntax::is_condition_command(name, config) => ConditionalMeaning::Other,
            _ => ConditionalMeaning::Ordinary,
        }
    }

    pub(super) fn assigned(&self, name: &str) -> bool {
        self.binding(name).is_some()
    }

    pub(super) fn declare_switch(&mut self, name: &str) {
        self.bind(name, ConditionalBinding::Switch, false);
    }

    fn is_switch(&self, name: &str) -> bool {
        name.starts_with("if")
            && matches!(self.binding(name), Some((ConditionalBinding::Switch, _)))
    }

    pub(super) fn proven_switch_read(
        &self,
        source: &str,
        name: &str,
        end: usize,
        visible: impl Fn(&str) -> bool,
    ) -> bool {
        if self.is_switch(name) {
            return !self.global && visible(name);
        }
        let (setter, global) = if name == "global" {
            if self.global || self.assigned(name) || !visible(name) {
                return false;
            }
            let Some((setter, _)) = syntax::command_at(source, syntax::skip_space(source, end))
            else {
                return false;
            };
            (setter, true)
        } else {
            (name, self.global)
        };
        if !self.switch_assignment(setter, global) {
            return false;
        }
        let value = if setter.ends_with("true") {
            "iftrue"
        } else {
            "iffalse"
        };
        [setter, "let", value]
            .into_iter()
            .all(|key| !self.assigned(key) && visible(key))
    }

    fn switch_assignment(&self, name: &str, global: bool) -> bool {
        let Some(stem) = name
            .strip_suffix("true")
            .or_else(|| name.strip_suffix("false"))
        else {
            return false;
        };
        if stem.is_empty() || stem.len() > 128 || stem.starts_with("if") {
            return false;
        }
        matches!(self.binding(&format!("if{stem}")), Some((ConditionalBinding::Switch, depth)) if !global || depth == 0)
    }

    pub(super) const fn enter(&mut self) {
        self.depth += 1;
    }

    pub(super) fn leave(&mut self) {
        self.depth = self.depth.saturating_sub(1);
        while self
            .scopes
            .last()
            .is_some_and(|scope| scope.depth > self.depth)
        {
            self.scopes.pop();
        }
    }

    pub(super) fn assign(&mut self, name: &str, meaning: ConditionalMeaning, global: bool) {
        self.bind(name, ConditionalBinding::Meaning(meaning), global);
    }

    fn bind(&mut self, name: &str, meaning: ConditionalBinding, global: bool) {
        self.names.insert(name);
        let depth = if global { 0 } else { self.depth };
        let scope = if global {
            for scope in &mut self.scopes {
                if scope.depth > 0 {
                    scope.values.remove(name);
                }
            }
            if self.scopes.first().is_none_or(|scope| scope.depth != 0) {
                self.scopes.insert(
                    0,
                    ConditionalBindingScope {
                        depth,
                        values: BindingPages::default(),
                    },
                );
            }
            &mut self.scopes[0].values
        } else {
            if self.scopes.last().is_none_or(|scope| scope.depth != depth) {
                self.scopes.push(ConditionalBindingScope {
                    depth,
                    values: BindingPages::default(),
                });
            }
            &mut self.scopes.last_mut().expect("binding scope").values
        };
        if scope.get(name) != Some(&meaning) {
            *scope.get_or_insert(name, meaning) = meaning;
        }
    }

    pub(super) fn observe(&mut self, source: &str, name: &str, end: usize, config: &Config) {
        self.observe_with_body(source, name, end, config, false, || {
            super::macro_body(source, name, end)
        });
    }

    pub(super) fn observe_with_body(
        &mut self,
        source: &str,
        name: &str,
        end: usize,
        config: &Config,
        uncertain: bool,
        body: impl FnOnce() -> Option<Range<usize>>,
    ) {
        let base = super::unstarred(name);
        if base == "global" {
            self.global = true;
            return;
        }
        if matches!(base, "long" | "outer" | "protected") {
            return;
        }
        if let Some((target, value, _, global)) = super::command_copy(source, base, end) {
            let mut meaning = self.meaning(value, config);
            if uncertain && meaning != self.meaning(target, config) {
                meaning = ConditionalMeaning::Other;
            }
            self.assign(target, meaning, self.global || global);
            self.global = false;
            return;
        }
        if let Some(declaration) = super::source_command_declaration(source, 0, name, end) {
            self.assign(
                &declaration.name,
                if super::opens_final_condition(&source[declaration.body]) {
                    ConditionalMeaning::Other
                } else {
                    ConditionalMeaning::Ordinary
                },
                self.global || base.starts_with("cs_gset"),
            );
            self.global = false;
            return;
        }
        let primitive = matches!(base, "def" | "gdef" | "edef" | "xdef" | "let" | "futurelet");
        if primitive
            || syntax::latex_macro_definition(base)
                && !base.ends_with("environment")
                && !base.ends_with("Environment")
        {
            let mut target = syntax::skip_trivia(source, end);
            if source.as_bytes().get(target) == Some(&b'{') {
                target = syntax::skip_trivia(source, target + 1);
            }
            if let Some((target_name, target_end)) = syntax::command_at(source, target) {
                let mut meaning = if body().is_some_and(|body| {
                    super::opens_final_condition(&source[body.start + 1..body.end - 1])
                }) {
                    ConditionalMeaning::Other
                } else {
                    ConditionalMeaning::Ordinary
                };
                if matches!(base, "let" | "futurelet") {
                    let mut operand = syntax::skip_trivia(source, target_end);
                    if base == "futurelet" {
                        operand = syntax::tex_token_end(source, operand)
                            .map_or(source.len(), |finish| syntax::skip_trivia(source, finish));
                    } else if source.as_bytes().get(operand) == Some(&b'=') {
                        operand = syntax::skip_trivia(source, operand + 1);
                    }
                    if let Some((value, _)) = syntax::command_at(source, operand) {
                        meaning = self.meaning(value.trim_end_matches('*'), config);
                    }
                }
                if base != "providecommand"
                    || !self.assigned(target_name)
                        && self.meaning(target_name, config) == ConditionalMeaning::Ordinary
                {
                    if uncertain && meaning != self.meaning(target_name, config) {
                        meaning = ConditionalMeaning::Other;
                    }
                    self.assign(
                        target_name,
                        meaning,
                        self.global || matches!(base, "gdef" | "xdef"),
                    );
                }
            }
        }
        self.global = false;
    }
}

pub(super) fn canonical_condition_control(name: &str) -> &str {
    match name {
        "MH_let:NwN" => "let",
        "MH_else:" | "else:" => "else",
        "MH_or:" | "or:" => "or",
        "MH_fi:" | "fi:" => "fi",
        "MH_if_num:w" => "ifnum",
        "MH_if_dim:w" => "ifdim",
        "MH_if_case:w" => "ifcase",
        "ltx@newif" | "newife" => "newif",
        _ => name,
    }
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
#[derive(Default)]
pub struct LoaderBranches {
    stack: Vec<Option<bool>>,
    inherited: usize,
    unless: Option<(usize, bool)>,
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
impl LoaderBranches {
    pub(crate) fn restore(&mut self, stack: &[Option<bool>]) {
        stack.clone_into(&mut self.stack);
        self.inherited = self.stack.len();
    }

    pub(crate) fn control(command: &str, config: &Config) -> bool {
        ConditionalBindings::builtin_meaning(canonical_condition_control(command), config)
            != ConditionalMeaning::Ordinary
    }

    pub(crate) fn observe(&mut self, source: &str, command: &str, end: usize, config: &Config) {
        let name = canonical_condition_control(command);
        let meaning = ConditionalBindings::builtin_meaning(name, config);
        let unless = self
            .unless
            .take()
            .filter(|(at, _)| *at == end - command.len() - 1);
        if meaning == ConditionalMeaning::Ordinary {
            return;
        }
        let rebound = config.syntax.commands.contains_key(name)
            || (name != command && config.syntax.commands.contains_key(command));
        match meaning {
            ConditionalMeaning::Unless => {
                self.unless = Some((syntax::skip_trivia(source, end), rebound));
            }
            ConditionalMeaning::Fi if !rebound => {
                self.stack.pop();
                self.inherited = self.inherited.min(self.stack.len());
            }
            ConditionalMeaning::Else | ConditionalMeaning::Fi | ConditionalMeaning::Or => {
                if let Some(active) = self.stack.last_mut() {
                    *active = active.and_then(|value| {
                        (!rebound && meaning == ConditionalMeaning::Else).then_some(!value)
                    });
                }
            }
            ConditionalMeaning::True | ConditionalMeaning::False => {
                let known = !rebound && !unless.is_some_and(|(_, changed)| changed);
                self.stack.push(
                    known.then_some((meaning == ConditionalMeaning::True) != unless.is_some()),
                );
            }
            ConditionalMeaning::Case | ConditionalMeaning::Other => self.stack.push(None),
            ConditionalMeaning::Ordinary => (),
        }
    }

    pub(crate) fn visible(&self) -> bool {
        self.stack.len() == self.inherited && self.stack.iter().all(|branch| *branch == Some(true))
    }

    pub(crate) const fn inherited(&self) -> usize {
        self.inherited
    }

    pub(crate) fn copy_stack(&self, target: &mut Vec<Option<bool>>) {
        target.clone_from(&self.stack);
    }

    pub(crate) fn finish(self) -> Vec<Option<bool>> {
        self.stack
    }
}

#[derive(Clone)]
pub(super) struct ActiveCondition {
    pub(super) start: usize,
    pub(super) meaning: ConditionalMeaning,
    pub(super) selected: Option<i32>,
    pub(super) branch: i32,
    pub(super) had_else: bool,
}

// Read operands whose token boundaries are fixed without macro expansion.
// A comment or an expandable continuation keeps the test dynamic.
pub(super) fn literal_integer(source: &str, start: usize) -> Option<(i64, usize)> {
    let mut cursor = syntax::skip_trivia(source, start);
    let mut sign = 1i64;
    while matches!(source.as_bytes().get(cursor), Some(b'+' | b'-')) {
        if source.as_bytes()[cursor] == b'-' {
            sign = -sign;
        }
        cursor = syntax::skip_trivia(source, cursor + 1);
    }
    if source.as_bytes().get(cursor) == Some(&b'`') {
        cursor += 1;
        let escaped = source.as_bytes().get(cursor) == Some(&b'\\');
        let character = cursor + usize::from(escaped);
        let value = if source.get(character..)?.starts_with("^^") {
            let (value, finish) = crate::source::character_reader::read_sequence(
                source,
                character,
                source.len(),
                crate::config::EngineProfile::Common,
                || None,
            )
            .ok()?;
            if escaped
                && value.is_ascii_alphabetic()
                && source
                    .as_bytes()
                    .get(finish)
                    .is_some_and(u8::is_ascii_alphabetic)
            {
                return None;
            }
            cursor = finish;
            i64::from(u32::from(value))
        } else if escaped {
            let (name, end) = syntax::command_at(source, cursor)?;
            if name.chars().count() != 1 {
                return None;
            }
            cursor = end;
            name.chars().next()? as i64
        } else {
            let value = source[cursor..].chars().next()?;
            cursor += value.len_utf8();
            value as i64
        };
        return Some((sign * value, cursor));
    }
    let radix = match source.as_bytes().get(cursor) {
        Some(b'\'') => {
            cursor += 1;
            8
        }
        Some(b'"') => {
            cursor += 1;
            16
        }
        _ => 10,
    };
    let digits = cursor;
    while source[cursor..]
        .chars()
        .next()
        .is_some_and(|c| c.is_digit(radix))
    {
        cursor += 1;
    }
    if cursor == digits || source.as_bytes().get(cursor) == Some(&b'%') {
        return None;
    }
    Some((
        sign * i64::from_str_radix(&source[digits..cursor], radix).ok()?,
        cursor,
    ))
}

fn literal_dimension(source: &str, start: usize) -> Option<(i64, usize)> {
    let mut cursor = syntax::skip_trivia(source, start);
    let mut sign = 1i64;
    while matches!(source.as_bytes().get(cursor), Some(b'+' | b'-')) {
        if source.as_bytes()[cursor] == b'-' {
            sign = -sign;
        }
        cursor = syntax::skip_trivia(source, cursor + 1);
    }
    let begin = cursor;
    while source
        .as_bytes()
        .get(cursor)
        .is_some_and(u8::is_ascii_digit)
    {
        cursor += 1;
    }
    let mut integer = if begin == cursor {
        0
    } else {
        source[begin..cursor].parse::<i64>().ok()?
    };
    let mut fraction = 0i64;
    let mut digits = cursor != begin;
    if matches!(source.as_bytes().get(cursor), Some(b'.' | b',')) {
        cursor += 1;
        let decimal = cursor;
        while source
            .as_bytes()
            .get(cursor)
            .is_some_and(u8::is_ascii_digit)
        {
            cursor += 1;
        }
        digits |= cursor > decimal;
        // TeX's round_decimals reads at most seventeen fractional digits.
        for digit in source.as_bytes()[decimal..cursor].iter().take(17).rev() {
            fraction = (fraction + i64::from(*digit - b'0') * 131_072) / 10;
        }
        fraction = (fraction + 1) / 2;
    }
    if !digits || source.as_bytes().get(cursor) == Some(&b'%') {
        return None;
    }
    cursor = syntax::skip_trivia(source, cursor);
    let unit = source.get(cursor..cursor + 2)?.to_ascii_lowercase();
    if unit == "sp" {
        return Some((sign * integer, cursor + 2));
    }
    let (numerator, denominator) = match unit.as_str() {
        "pt" => (1, 1),
        "pc" => (12, 1),
        "in" => (7227, 100),
        "bp" => (7227, 7200),
        "cm" => (7227, 254),
        "mm" => (7227, 2540),
        "dd" => (1238, 1157),
        "cc" => (14856, 1157),
        _ => return None,
    };
    // Use TeX's rational unit conversion and truncation in scaled points.
    let converted = integer.checked_mul(numerator)?;
    integer = converted / denominator;
    fraction = (numerator * fraction + 65_536 * (converted % denominator)) / denominator;
    let scaled = integer.checked_mul(65_536)?.checked_add(fraction)?;
    if scaled > 1_073_741_823 {
        return None;
    }
    Some((sign * scaled, cursor + 2))
}

pub(super) fn numeric_operand_end(
    source: &str,
    mut start: usize,
    dimension: bool,
) -> Option<usize> {
    loop {
        start = syntax::skip_trivia(source, start);
        let literal = if dimension {
            literal_dimension(source, start)
        } else {
            literal_integer(source, start)
        };
        if let Some((_, end)) = literal {
            return Some(end);
        }
        while matches!(source.as_bytes().get(start), Some(b'+' | b'-')) {
            start = syntax::skip_trivia(source, start + 1);
        }
        let (name, end) = syntax::command_at(source, start)?;
        // A conditional can expand to the number being scanned. Keep its
        // control tokens visible so its own branches are paired independently.
        if super::primitive_condition(name) {
            return None;
        }
        return match name {
            "the" | "number" => {
                start = end;
                continue;
            }
            "catcode" | "lccode" | "uccode" | "sfcode" | "mathcode" | "delcode" | "count"
            | "dimen" | "skip" => literal_integer(source, end).map(|(_, finish)| finish),
            "numexpr" | "dimexpr" => {
                let mut cursor = end;
                while cursor < source.len() {
                    if source.as_bytes()[cursor] == b'%' {
                        cursor = syntax::line_end(source, cursor);
                    } else if let Some((name, finish)) = syntax::command_at(source, cursor) {
                        if super::primitive_condition(name) {
                            return None;
                        }
                        if name == "relax" {
                            return Some(finish);
                        }
                        cursor = finish;
                    } else {
                        cursor += source[cursor..].chars().next()?.len_utf8();
                    }
                }
                None
            }
            _ => Some(end),
        };
    }
}

fn integer_operand_is_group_character(source: &str, start: usize) -> bool {
    let mut cursor = syntax::skip_trivia(source, start);
    while matches!(source.as_bytes().get(cursor), Some(b'+' | b'-')) {
        cursor = syntax::skip_trivia(source, cursor + 1);
    }
    if source.as_bytes().get(cursor) != Some(&b'`') {
        return false;
    }
    matches!(source.as_bytes().get(cursor + 1), Some(b'{' | b'}'))
}

pub(super) fn numeric_test_end(source: &str, name: &str, start: usize) -> Option<usize> {
    let dimension = name.contains("dim");
    if !dimension && integer_operand_is_group_character(source, start) {
        return None;
    }
    let left = numeric_operand_end(source, start, dimension)?;
    if name == "ifodd" {
        return Some(left);
    }
    let relation = syntax::skip_trivia(source, left);
    if !matches!(source.as_bytes().get(relation), Some(b'<' | b'=' | b'>')) {
        return None;
    }
    let right = relation + 1;
    if !dimension && integer_operand_is_group_character(source, right) {
        return None;
    }
    numeric_operand_end(source, right, dimension)
}

pub(super) fn literal_numeric_condition(
    source: &str,
    name: &str,
    end: usize,
    bindings: &ConditionalBindings,
) -> Option<(ConditionalMeaning, usize)> {
    let dimensions = matches!(name, "ifdim" | "ifabsdim" | "ifpdfabsdim");
    if !dimensions && !matches!(name, "ifnum" | "ifabsnum" | "ifpdfabsnum" | "ifodd")
        || bindings.assigned(name)
    {
        return None;
    }
    let read = |start| {
        if dimensions {
            literal_dimension(source, start)
        } else {
            literal_integer(source, start)
        }
    };
    if !dimensions && integer_operand_is_group_character(source, end) {
        return None;
    }
    let (mut left, mut finish) = read(end)?;
    let result = if name == "ifodd" {
        left % 2 != 0
    } else {
        let relation = syntax::skip_trivia(source, finish);
        let operator = *source.as_bytes().get(relation)?;
        if !matches!(operator, b'<' | b'=' | b'>') {
            return None;
        }
        if !dimensions && integer_operand_is_group_character(source, relation + 1) {
            return None;
        }
        let (mut right, next) = read(relation + 1)?;
        finish = next;
        if name.contains("abs") {
            left = left.checked_abs()?;
            right = right.checked_abs()?;
        }
        match operator {
            b'<' => left < right,
            b'>' => left > right,
            _ => left == right,
        }
    };
    if source.as_bytes().get(finish) == Some(&b'%') {
        return None;
    }
    if source.as_bytes().get(finish) == Some(&b'\\') {
        let (continuation, _) = syntax::command_at(source, finish)?;
        if continuation != "relax" || bindings.assigned(continuation) {
            return None;
        }
    }
    if source
        .as_bytes()
        .get(finish)
        .is_some_and(u8::is_ascii_whitespace)
    {
        finish += 1;
    }
    Some((
        if result {
            ConditionalMeaning::True
        } else {
            ConditionalMeaning::False
        },
        finish,
    ))
}

pub(super) fn literal_case_number(
    source: &str,
    end: usize,
    bindings: &ConditionalBindings,
) -> Option<(i32, usize)> {
    let (value, mut cursor) = literal_integer(source, end)?;
    let value = i32::try_from(value).ok()?;
    if value == i32::MIN {
        return None;
    }
    match source.as_bytes().get(cursor) {
        Some(b'%') => return None,
        Some(b'\\') => {
            let (name, _) = syntax::command_at(source, cursor)?;
            if name != "relax" || bindings.assigned(name) {
                return None;
            }
        }
        _ => (),
    }
    if source
        .as_bytes()
        .get(cursor)
        .is_some_and(u8::is_ascii_whitespace)
    {
        cursor += 1;
    }
    Some((value, cursor))
}

pub(super) fn inactive_branch_marker(
    source: &str,
    start: usize,
    config: &Config,
    bindings: &ConditionalBindings,
    stop_alternative: bool,
    case: bool,
) -> Option<(ConditionalMeaning, Range<usize>)> {
    let mut pos = start;
    let mut depth = 1usize;
    while pos < source.len() {
        let sequence_start = if source[pos..].starts_with("\\^^") {
            pos + 1
        } else {
            pos
        };
        if config.protect.dynamic_catcodes
            && syntax::untranslated_character_sequence_at(source, sequence_start).is_some()
        {
            pos = syntax::line_end(source, pos);
            continue;
        }
        match source.as_bytes()[pos] {
            b'%' => {
                pos = syntax::line_end(source, pos);
            }
            b'\\' => {
                let (name, end) = syntax::command_at(source, pos)?;
                let meaning = bindings.meaning(name.trim_end_matches('*'), config);
                if matches!(
                    meaning,
                    ConditionalMeaning::True
                        | ConditionalMeaning::False
                        | ConditionalMeaning::Case
                        | ConditionalMeaning::Other
                ) {
                    depth += 1;
                } else if meaning == ConditionalMeaning::Fi {
                    depth -= 1;
                    if depth == 0 {
                        return Some((meaning, pos..end));
                    }
                } else if depth == 1
                    && stop_alternative
                    && (meaning == ConditionalMeaning::Else
                        || case && meaning == ConditionalMeaning::Or)
                {
                    return Some((meaning, pos..end));
                }
                pos = end;
            }
            _ => pos += source[pos..].chars().next()?.len_utf8(),
        }
    }
    None
}

pub(super) fn dead_branch_needs_protection(
    source: &str,
    range: Range<usize>,
    config: &Config,
    compiled: &CompiledSyntax,
    bindings: &ConditionalBindings,
) -> bool {
    #[derive(PartialEq, Eq)]
    enum Scope<'a> {
        Group,
        Environment(&'a str),
    }
    let text = &source[range];
    let Ok(tokens) = syntax::lex_layout_ranges(text, config, compiled, &[]) else {
        return true;
    };
    let mut stack = Vec::new();
    let mut conditions = 0usize;
    for token in &tokens {
        match token.kind {
            TokenKind::Math
            | TokenKind::Protected
            | TokenKind::OpenBracket
            | TokenKind::CloseBracket => return true,
            TokenKind::OpenBrace => stack.push(Scope::Group),
            TokenKind::CloseBrace => {
                if stack.pop() != Some(Scope::Group) {
                    return true;
                }
            }
            TokenKind::BeginEnvironment | TokenKind::EndEnvironment => {
                let Some((name, begin, _)) = token.environment_at(text) else {
                    return true;
                };
                if begin {
                    stack.push(Scope::Environment(name));
                } else if stack.pop() != Some(Scope::Environment(name)) {
                    return true;
                }
            }
            TokenKind::Command => {
                let name = syntax::command_at(text, token.span.start)
                    .expect("command token")
                    .0
                    .trim_end_matches('*');
                match bindings.meaning(name, config) {
                    ConditionalMeaning::True
                    | ConditionalMeaning::False
                    | ConditionalMeaning::Case
                    | ConditionalMeaning::Other => conditions += 1,
                    ConditionalMeaning::Fi => {
                        if conditions == 0 {
                            return true;
                        }
                        conditions -= 1;
                    }
                    ConditionalMeaning::Else | ConditionalMeaning::Or => (),
                    _ => return true,
                }
            }
            TokenKind::SpecialBegin(_) | TokenKind::SpecialMiddle(_) | TokenKind::SpecialEnd(_) => {
                return true;
            }
            _ => (),
        }
    }
    !stack.is_empty() || conditions != 0
}
