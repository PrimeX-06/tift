use super::Config;
use super::declarations::ProtectionConfig;
use std::collections::HashSet;
use std::ops::Range;
use std::sync::Arc;

/// An exact protection result plus proof that its source has no open scanner state.
#[derive(Clone)]
pub(super) struct ProtectionCheckpoint {
    pub(super) end: usize,
    pub(super) digest: blake3::Hash,
    pub(super) config: Arc<ProtectionConfig>,
    pub(super) ranges: Arc<Vec<Range<usize>>>,
    hasher: blake3::Hasher,
    bindings: Option<Arc<HashSet<String>>>,
}

pub(super) struct ValidatedAppend<'a> {
    suffix: &'a str,
    suffix_start: usize,
    digest: blake3::Hash,
    hasher: blake3::Hasher,
    bindings: Option<Arc<HashSet<String>>>,
}

impl ValidatedAppend<'_> {
    pub(super) const fn digest(&self) -> blake3::Hash {
        self.digest
    }

    pub(super) fn hasher(&self) -> blake3::Hasher {
        self.hasher.clone()
    }
}

pub(super) struct AppendPlan<'a> {
    suffix_start: usize,
    suffix: &'a str,
    digest: blake3::Hash,
    hasher: blake3::Hasher,
    bindings: Arc<HashSet<String>>,
    scan_bytes: usize,
}

impl ProtectionCheckpoint {
    pub(super) fn scanned(
        source: &str,
        digest: blake3::Hash,
        input_config: &Config,
        config: Arc<ProtectionConfig>,
        ranges: Arc<Vec<Range<usize>>>,
        hasher: blake3::Hasher,
    ) -> Self {
        let bindings = prove_fragment(source, input_config, &HashSet::new()).map(Arc::new);
        Self {
            end: source.len(),
            digest,
            config,
            ranges,
            hasher,
            bindings,
        }
    }

    pub(super) fn validate_append<'a>(
        &self,
        source: &'a str,
        previous_len: usize,
        config: &Config,
    ) -> Option<ValidatedAppend<'a>> {
        if self.end != previous_len || !self.config.matches(config) {
            return None;
        }
        let prefix = source.get(..self.end)?;
        let suffix = source.get(self.end..)?;
        if blake3::hash(prefix.as_bytes()) != self.digest {
            return None;
        }
        let mut hasher = self.hasher.clone();
        hasher.update(suffix.as_bytes());
        Some(ValidatedAppend {
            suffix,
            suffix_start: self.end,
            digest: hasher.finalize(),
            hasher,
            bindings: self.bindings.clone(),
        })
    }

    pub(super) fn is_exact(&self, source: &str, config: &Config) -> bool {
        self.end == source.len()
            && self.config.matches(config)
            && blake3::hash(source.as_bytes()) == self.digest
    }

    pub(super) fn resumes_whitespace(&self, source: &str) -> bool {
        source.len() == self.end && blake3::hash(source.as_bytes()) == self.digest
            || self.bindings.is_some()
                && source
                    .get(..self.end)
                    .is_some_and(|prefix| blake3::hash(prefix.as_bytes()) == self.digest)
                && source
                    .get(self.end..)
                    .is_some_and(|suffix| suffix.bytes().all(|byte| byte.is_ascii_whitespace()))
    }
}

impl<'a> ValidatedAppend<'a> {
    pub(super) fn plan(self, config: &Config) -> Option<AppendPlan<'a>> {
        let mut bindings = self.bindings?;
        let added = prove_fragment(self.suffix, config, &bindings)?;
        let scan_bytes = if added.is_empty() {
            0
        } else {
            self.suffix.len()
        };
        if !added.is_empty() {
            Arc::make_mut(&mut bindings).extend(added);
        }
        Some(AppendPlan {
            suffix_start: self.suffix_start,
            suffix: self.suffix,
            digest: self.digest,
            hasher: self.hasher,
            bindings,
            scan_bytes,
        })
    }
}

impl AppendPlan<'_> {
    pub(super) const fn scan_bytes(&self) -> usize {
        self.scan_bytes
    }

    pub(super) const fn suffix(&self) -> &str {
        self.suffix
    }

    pub(super) fn ranges(
        &self,
        prefix: &Arc<Vec<Range<usize>>>,
        suffix: &[Range<usize>],
    ) -> Arc<Vec<Range<usize>>> {
        if suffix.is_empty() {
            return Arc::clone(prefix);
        }
        let offset = self.suffix_start;
        let mut ranges = Vec::with_capacity(prefix.len() + suffix.len());
        ranges.extend(prefix.iter().cloned());
        ranges.extend(
            suffix
                .iter()
                .map(|range| offset + range.start..offset + range.end),
        );
        crate::ranges::merge_ranges(&mut ranges);
        Arc::new(ranges)
    }

    pub(super) fn finish(
        self,
        config: Arc<ProtectionConfig>,
        ranges: Arc<Vec<Range<usize>>>,
    ) -> ProtectionCheckpoint {
        let end = self.suffix_start + self.suffix.len();
        ProtectionCheckpoint {
            end,
            digest: self.digest,
            config,
            ranges,
            hasher: self.hasher,
            bindings: Some(self.bindings),
        }
    }
}

fn prove_fragment(
    source: &str,
    config: &Config,
    prior_bindings: &HashSet<String>,
) -> Option<HashSet<String>> {
    if !super::declarations::checkpoint_config_supported(config) {
        return None;
    }

    let mut added = HashSet::new();
    let mut cursor = 0;
    while cursor < source.len() {
        if source.as_bytes()[cursor] == b'\\' {
            let (command, command_end) = super::command_at(source, cursor)?;
            let base = command.trim_end_matches('*');
            if !matches!(
                base,
                "newcommand" | "renewcommand" | "providecommand" | "def" | "gdef" | "edef" | "xdef"
            ) {
                return None;
            }
            if config.syntax.commands.contains_key(base)
                || config.protect.commands.iter().any(|name| name == base)
            {
                return None;
            }
            let declaration =
                super::context_macro_declaration(source, cursor, command, command_end)?;
            if declaration.environment
                || declaration.name.is_empty()
                || !declaration
                    .name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphabetic())
                || !super::declaration_ordinary_binding_name(&declaration.name)
                || prior_bindings.contains(&declaration.name)
                || added.contains(&declaration.name)
                || config.syntax.commands.contains_key(&declaration.name)
                || config
                    .protect
                    .commands
                    .iter()
                    .any(|name| name == &declaration.name)
            {
                return None;
            }
            let body = super::macro_body(source, command, command_end)?;
            let finish = declaration.span.end;
            if finish <= cursor
                || finish > source.len()
                || body.start >= body.end
                || body.end > finish
                || source.as_bytes().get(body.start) != Some(&b'{')
                || source.as_bytes().get(body.end - 1) != Some(&b'}')
                || !literal_macro_body(&source[body.start + 1..body.end - 1])
                || !definition_spelling_is_literal(
                    source,
                    cursor,
                    finish,
                    command_end,
                    &declaration.name,
                )
            {
                return None;
            }
            added.insert(declaration.name);
            cursor = finish;
            continue;
        }

        let character = source[cursor..].chars().next()?;
        if !is_inert_text(character) {
            return None;
        }
        cursor += character.len_utf8();
    }
    Some(added)
}

fn definition_spelling_is_literal(
    source: &str,
    start: usize,
    end: usize,
    command_end: usize,
    target: &str,
) -> bool {
    let definition = &source[start..end];
    if definition.contains(['%', '^', '$', '&', '~', '_', '`']) {
        return false;
    }
    let slashes: Vec<_> = memchr::memchr_iter(b'\\', definition.as_bytes()).collect();
    if slashes.len() != 2 || slashes[0] != 0 {
        return false;
    }
    let target_start = start + slashes[1];
    if target_start < command_end {
        return false;
    }
    super::command_at(source, target_start)
        .is_some_and(|(name, finish)| name == target && finish <= end)
}

fn is_inert_text(character: char) -> bool {
    character.is_alphanumeric()
        || character.is_whitespace()
        || matches!(character, '.' | ',' | ';' | ':' | '-' | '(' | ')' | '/')
}

fn literal_macro_body(source: &str) -> bool {
    let mut cursor = 0;
    while cursor < source.len() {
        let character = source[cursor..].chars().next().unwrap();
        if character == '#' {
            let Some(next) = source.as_bytes().get(cursor + 1) else {
                return false;
            };
            if !matches!(next, b'#' | b'1'..=b'9') {
                return false;
            }
            cursor += 2;
        } else if is_inert_text(character) {
            cursor += character.len_utf8();
        } else {
            return false;
        }
    }
    true
}
