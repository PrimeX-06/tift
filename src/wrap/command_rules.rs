//! Static command families and orthogonal prose-layout policies.

macro_rules! text_argument_kind {
    (custom) => {
        true
    };
    (ordinary) => {
        false
    };
}

// Generate every view from one declaration while retaining direct string dispatch.
macro_rules! text_argument_rules {
    ($($kind:ident, $signature:expr => [$($name:literal),+ $(,)?]),+ $(,)?) => {
        pub(super) const ARGUMENT_COMMANDS: &[&str] = &[$($($name,)+)+];

        pub(super) fn argument_signature(name: &str) -> Option<&'static [&'static str]> {
            match name {
                $($($name => Some($signature),)+)+
                _ => None,
            }
        }

        pub(super) fn custom_body_command(name: &str) -> bool {
            match name {
                $($($name => text_argument_kind!($kind),)+)+
                _ => false,
            }
        }
    };
}

text_argument_rules! {
    ordinary, &["om"] => ["caption", "caption*", "footnote", "footnotetext", "blockquote"],
    custom, &["mmm"] => ["longnewglossaryentry"],
    ordinary, &["mom"] => ["captionof", "captionof*"],
    ordinary, &["omm"] => ["textcolor", "href"],
    ordinary, &["om", "om"] => ["bicaption", "bisubcaption", "subbicaption"],
    ordinary, &["m", "m"] => ["bicaption*", "bisubcaption*", "subbicaption*"],
    ordinary, &["m"] => [
        "emph", "textbf", "textit", "textsf", "textrm", "textsc", "textnormal", "textup",
        "textsl", "underline", "author", "thanks",
    ],
    custom, &["m"] => ["intertext", "shortintertext"],
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum BodyShape {
    Braced,
    Optional,
    InlineOption,
    Pair,
    QuotedLanguage,
    Language,
    Overlay,
    Link,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LinePolicy {
    SingleCall,
    SingleBody,
    MultilineBody,
    Unrestricted,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PhrasePolicy {
    Words,
    Prepositions,
    Components,
}

#[derive(Clone, Copy)]
pub(super) struct PackageProse {
    pub package: &'static str,
    pub shape: BodyShape,
    pub lines: LinePolicy,
    pub phrases: PhrasePolicy,
    pub predecessor: bool,
}

impl PackageProse {
    const fn new(package: &'static str, shape: BodyShape) -> Self {
        Self {
            package,
            shape,
            lines: match shape {
                BodyShape::Overlay | BodyShape::Language => LinePolicy::MultilineBody,
                BodyShape::InlineOption => LinePolicy::SingleBody,
                _ => LinePolicy::SingleCall,
            },
            phrases: PhrasePolicy::Words,
            predecessor: false,
        }
    }

    const fn preceded(self) -> Self {
        Self {
            predecessor: true,
            ..self
        }
    }

    const fn multiline(self) -> Self {
        Self {
            lines: LinePolicy::MultilineBody,
            ..self
        }
    }

    const fn unrestricted(self) -> Self {
        Self {
            lines: LinePolicy::Unrestricted,
            ..self
        }
    }

    const fn phrases(self, phrases: PhrasePolicy) -> Self {
        Self { phrases, ..self }
    }
}

macro_rules! package_prose_rules {
    ($($rule:expr => [$($name:literal),+ $(,)?]),+ $(,)?) => {
        pub(super) const PACKAGE_COMMANDS: &[&str] = &[$($($name,)+)+];

        pub(super) fn package_prose(name: &str) -> Option<PackageProse> {
            match name {
                $($($name => Some($rule),)+)+
                _ => None,
            }
        }
    };
}

use BodyShape::{Braced, InlineOption, Language, Link, Optional, Overlay, Pair, QuotedLanguage};
use PhrasePolicy::{Components, Prepositions};

package_prose_rules! {
    PackageProse::new("babel", Language) => ["foreignlanguage"],
    PackageProse::new("beamer", Overlay) => ["only", "onslide", "uncover", "visible", "invisible"],
    PackageProse::new("hyperref", Link).preceded().unrestricted().phrases(Prepositions) => ["href"],
    PackageProse::new("csquotes", Braced).preceded().unrestricted().phrases(Prepositions) => ["blockquote"],
    PackageProse::new("csquotes", QuotedLanguage).preceded() => ["foreignquote"],
    PackageProse::new("todonotes", InlineOption).multiline() => ["todo"],
    PackageProse::new("authblk", Optional).phrases(Components) => ["affil"],
    PackageProse::new("changes", Optional).preceded() => ["added"],
    PackageProse::new("changes", Optional) => ["deleted", "highlight"],
    PackageProse::new("changes", Pair) => ["replaced"],
    PackageProse::new("endnotes", Optional) => ["endnote", "endnotetext"],
    PackageProse::new("pdfcomment", Optional) => ["pdfcomment"],
    PackageProse::new("parallel", Braced) => ["ParallelLText", "ParallelRText"],
    PackageProse::new("parcolumns", Optional) => ["colchunk"],
    PackageProse::new("pagenote", Braced) => ["pagenote"],
}

pub(super) fn package_command(name: &str) -> bool {
    custom_body_command(name) || package_prose(name).is_some()
}

pub(super) fn phrase_policy(name: &str) -> PhrasePolicy {
    package_prose(name).map_or(PhrasePolicy::Words, |rule| rule.phrases)
}

pub(super) fn overlay_command(name: &str) -> bool {
    package_prose(name).is_some_and(|rule| rule.shape == BodyShape::Overlay)
}
