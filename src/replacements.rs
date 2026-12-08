//! Literal and regular-expression substitutions before or after layout.

use std::borrow::Cow;
use std::ops::Range;

use crate::edit_plan::{EditHistory, EditPlan};
use crate::syntax;
use crate::{CompiledConfig, FileKind, FormatError};
use serde::{Deserialize, Serialize};

/// The layout stage at which a substitution runs.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum When {
    /// Substitute in the source before layout begins.
    #[default]
    Before,
    /// Substitute after the document has been laid out.
    After,
}
/// Whether a rule may modify literal or otherwise protected source.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Scope {
    /// Match only in gaps between protected source regions.
    #[default]
    Unprotected,
    /// Match against the whole document, including protected regions.
    All,
}
/// How to interpret the rule's search pattern.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum MatchMode {
    /// Match the search string verbatim.
    #[default]
    Literal,
    /// Use the standard regex engine and expand capture references.
    Regex,
    /// Allow backtracking constructs such as lookaround and backreferences.
    Enhanced,
}

/// A substitution rule. Rules in the same stage run in configuration order.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct ReplacementConfig {
    /// Nonempty search string or pattern, interpreted according to `match_mode`.
    pub find: String,
    /// Replacement text; capture references are expanded in the regex modes.
    pub replace: String,
    /// How to interpret `find` and `replace`.
    #[serde(rename = "match")]
    pub match_mode: MatchMode,
    /// Whether to apply this rule before or after layout.
    #[serde(rename = "stage")]
    pub when: When,
    /// Whether protected regions are eligible for substitution.
    pub scope: Scope,
    /// Disabled rules are skipped without compiling their patterns.
    pub enabled: bool,
    /// Maximum matches per document, including matches whose text is unchanged.
    pub count: Option<usize>,
    /// Backtracking budget for the enhanced regex engine.
    pub backtrack_limit: usize,
}
impl Default for ReplacementConfig {
    fn default() -> Self {
        Self {
            find: String::new(),
            replace: String::new(),
            match_mode: MatchMode::Literal,
            when: When::Before,
            scope: Scope::Unprotected,
            enabled: true,
            count: None,
            backtrack_limit: 1_000_000,
        }
    }
}

#[derive(Debug)]
enum Pattern {
    Literal(String),
    Regex(regex::Regex),
    Enhanced(fancy_regex::Regex),
}
/// An enabled substitution with its search pattern compiled for reuse.
#[derive(Debug)]
pub struct CompiledReplacement {
    pattern: Pattern,
    replacement: String,
    when: When,
    scope: Scope,
    count: Option<usize>,
}

/// Compiles enabled replacement rules.
///
/// # Errors
/// Returns an error for an empty search pattern or an invalid regular expression.
pub fn compile(rules: &[ReplacementConfig]) -> Result<Vec<CompiledReplacement>, String> {
    rules
        .iter()
        .filter(|rule| rule.enabled)
        .map(|rule| {
            if rule.find.is_empty() {
                return Err("replacement.find must not be empty".into());
            }
            let pattern = match rule.match_mode {
                MatchMode::Literal => Pattern::Literal(rule.find.clone()),
                MatchMode::Regex => {
                    Pattern::Regex(regex::Regex::new(&rule.find).map_err(|e| e.to_string())?)
                }
                MatchMode::Enhanced => Pattern::Enhanced(
                    fancy_regex::RegexBuilder::new(&rule.find)
                        .backtrack_limit(rule.backtrack_limit)
                        .build()
                        .map_err(|e| e.to_string())?,
                ),
            };
            Ok(CompiledReplacement {
                pattern,
                replacement: rule.replace.clone(),
                when: rule.when,
                scope: rule.scope,
                count: rule.count,
            })
        })
        .collect()
}

impl CompiledReplacement {
    fn propose_edits<'a>(
        &'a self,
        source: &str,
        offset: usize,
        remaining: &mut usize,
        edits: &mut EditPlan<'a>,
    ) -> Result<(), FormatError> {
        if *remaining == 0 {
            return Ok(());
        }
        match &self.pattern {
            Pattern::Literal(pattern) => {
                let matches = source.match_indices(pattern).take(*remaining);
                for (pos, matched) in matches {
                    Self::propose_match(
                        source,
                        offset,
                        pos..pos + matched.len(),
                        self.replacement.as_str(),
                        edits,
                    );
                    *remaining -= 1;
                }
            }
            Pattern::Regex(regex) => {
                let captures = regex.captures_iter(source).take(*remaining);
                for capture in captures {
                    let matched = capture.get_match();
                    let mut replacement = String::new();
                    capture.expand(&self.replacement, &mut replacement);
                    Self::propose_match(
                        source,
                        offset,
                        matched.start()..matched.end(),
                        replacement,
                        edits,
                    );
                    *remaining -= 1;
                }
            }
            Pattern::Enhanced(regex) => {
                let captures = regex.captures_iter(source).take(*remaining);
                for capture in captures {
                    let capture = capture.map_err(|e| FormatError::Replacement(e.to_string()))?;
                    let matched = capture
                        .get(0)
                        .expect("capture group zero contains the entire match");
                    let mut replacement = String::new();
                    capture.expand(&self.replacement, &mut replacement);
                    Self::propose_match(
                        source,
                        offset,
                        matched.start()..matched.end(),
                        replacement,
                        edits,
                    );
                    *remaining -= 1;
                }
            }
        }
        Ok(())
    }

    fn propose_match<'a>(
        source: &str,
        offset: usize,
        range: Range<usize>,
        replacement: impl Into<Cow<'a, str>>,
        edits: &mut EditPlan<'a>,
    ) {
        let replacement = replacement.into();
        if &source[range.clone()] != replacement.as_ref() {
            edits.replace(offset + range.start..offset + range.end, replacement);
        }
    }
}

pub(crate) fn is_active(config: &CompiledConfig, when: When) -> bool {
    config.replacements.iter().any(|rule| rule.when == when)
}

/// Applies the configured TeX replacements for one formatting stage.
///
/// # Errors
/// Returns a formatting error when replacement evaluation fails.
pub fn apply(source: &str, config: &CompiledConfig, when: When) -> Result<String, FormatError> {
    apply_for_kind(source, FileKind::Tex, config, when)
}

/// Applies replacements using syntax rules for the selected file kind.
///
/// # Errors
/// Returns a formatting error when parsing or replacement evaluation fails.
pub fn apply_for_kind(
    source: &str,
    kind: FileKind,
    config: &CompiledConfig,
    when: When,
) -> Result<String, FormatError> {
    apply_recording(source, kind, config, when, None).map(std::borrow::Cow::into_owned)
}

pub(crate) fn apply_recording<'s>(
    source: &'s str,
    kind: FileKind,
    config: &CompiledConfig,
    when: When,
    mut history: Option<&mut EditHistory>,
) -> Result<std::borrow::Cow<'s, str>, FormatError> {
    let mut text = std::borrow::Cow::Borrowed(source);
    let mut protected = None;
    let stage_rules = config.replacements.iter().filter(|rule| rule.when == when);
    for rule in stage_rules {
        let mut remaining = rule.count.unwrap_or(usize::MAX);
        let mut edits = EditPlan::new();
        if rule.scope == Scope::All {
            rule.propose_edits(&text, 0, &mut remaining, &mut edits)?;
        } else {
            let ranges = match &mut protected {
                Some(ranges) => ranges,
                slot @ None => slot.insert(match kind {
                    FileKind::Bibtex => crate::bibtex::protected_ranges(&text),
                    FileKind::Bst => crate::bst::protected_ranges(&text, true),
                    FileKind::Ist => crate::ist::protected_ranges(&text, true),
                    _ => {
                        syntax::protected_ranges_with_syntax(&text, &config.config, &config.syntax)?
                    }
                }),
            };
            let mut pos = 0usize;
            for range in ranges {
                rule.propose_edits(&text[pos..range.start], pos, &mut remaining, &mut edits)?;
                pos = range.end;
            }
            rule.propose_edits(&text[pos..], pos, &mut remaining, &mut edits)?;
        }
        if !edits.is_empty() {
            text = std::borrow::Cow::Owned(edits.apply_recording(&text, history.as_deref_mut())?);
            protected = None;
        }
    }
    Ok(text)
}
