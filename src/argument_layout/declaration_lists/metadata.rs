//! Static metadata for standalone declaration readers.

use super::{ForeachListMode, package_options};

#[derive(Clone, Copy)]
pub(super) enum Gate {
    Always,
    SelectedCommas,
    Commas,
    GraphicsPaths,
    Listings,
}

impl Gate {
    fn enabled(self, name: &str, options: &super::super::ArgumentLayoutConfig) -> bool {
        match self {
            Self::Always => true,
            Self::SelectedCommas => {
                options.split_commas && options.commands.iter().any(|command| command == name)
            }
            Self::Commas => options.split_commas,
            Self::GraphicsPaths => options.graphics_paths != ForeachListMode::Preserve,
            Self::Listings => options.listings_literate || options.split_commas,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Context {
    Any,
    Package(&'static str),
    DocumentClass(&'static str),
}

#[derive(Clone, Copy)]
pub(super) enum Protection {
    Opaque,
    BibFields,
    Caption,
    Operands,
    Glossary,
}

#[derive(Clone, Copy)]
pub(super) enum Record {
    Bib,
    Glossary,
    Hyphenation,
    FontShape,
    ListingsLanguage,
}

#[derive(Clone, Copy)]
pub(super) enum Layout {
    KeyList,
    BookmarkDefinitions,
    Chemistry,
    Records(Record),
    Address,
    Authoring,
    Sourcemap,
    BibliographyDriver,
    GraphicsPaths,
    ListingsSet,
    ListingsStyle,
    PackageOptions,
}

#[derive(Clone, Copy)]
pub(super) struct Declaration<'a> {
    pub name: &'a str,
    pub signature: &'static [u8],
    pub context: Context,
    pub protection: Protection,
    pub layout: Layout,
}

macro_rules! declarations {
    ($($name:literal $(| $alias:literal)* => ($signature:literal, $gate:ident,
        $context:expr, $protection:ident, $layout:expr)),* $(,)?) => {
        pub(super) fn declaration<'a>(
            raw_name: &'a str,
            options: &super::super::ArgumentLayoutConfig,
        ) -> Option<Declaration<'a>> {
            match raw_name {
                $($name $(| $alias)* if Gate::$gate.enabled($name, options) => {
                    Some(Declaration {
                        name: $name,
                        signature: $signature,
                        context: $context,
                        protection: Protection::$protection,
                        layout: $layout,
                    })
                },)*
                _ if options.split_commas => {
                    // Only package-option readers have a signature fallback. The
                    // fixed readers above retain precedence when their gates pass.
                    let signature = package_options::signature(raw_name)?;
                    Some(Declaration {
                        name: raw_name,
                        signature,
                        context: Context::Any,
                        protection: Protection::Opaque,
                        layout: Layout::PackageOptions,
                    })
                }
                _ => None,
            }
        }
    };
}

use Context::{Any, DocumentClass, Package};
use Layout::{
    Address, Authoring, BibliographyDriver, BookmarkDefinitions, Chemistry, GraphicsPaths, KeyList,
    ListingsSet, ListingsStyle, Records, Sourcemap,
};

// Activation remains a deliberately broader source prefilter in the parent;
// these gates apply to individual invocations, not to whole-source detection.
declarations! {
    "bib" => (b"mmm", Commas, Package("amsrefs"), BibFields, Records(Record::Bib)),
    "newgeometry" => (b"m", SelectedCommas, Package("geometry"), Opaque, KeyList),
    "captionsetup" => (b"og", Commas, Package("caption"), Caption, KeyList),
    "pdfstringdefDisableCommands" => (b"m", Always, Package("hyperref"), Operands, BookmarkDefinitions),
    "hyphenation" => (b"m", Always, Any, Opaque, Records(Record::Hyphenation)),
    "DeclareSourcemap" => (b"m", Always, Package("biblatex"), Operands, Sourcemap),
    "address" => (b"m", Always, DocumentClass("letter"), Opaque, Address),
    "newglossaryentry" => (b"mm", Always, Any, Glossary, Records(Record::Glossary)),
    "provideglossaryentry" => (b"mm", Always, Any, Glossary, Records(Record::Glossary)),
    "DeclareBibliographyDriver" => (b"mm", Always, Any, Opaque, BibliographyDriver),
    "longnewglossaryentry" | "longnewglossaryentry*" => (b"mmm", Always, Any, Glossary, Records(Record::Glossary)),
    "longprovideglossaryentry" => (b"mmm", Always, Any, Glossary, Records(Record::Glossary)),
    "lstdefinelanguage" => (b"omomm", Always, Any, Opaque, Records(Record::ListingsLanguage)),
    "chemfig" => (b"om", Always, Any, Operands, Chemistry),
    "DeclareFontShape" => (b"mmmmmm", Always, Any, Opaque, Records(Record::FontShape)),
    "affiliation" => (b"og", Always, DocumentClass("acmart"), Opaque, Authoring),
    "DeclareCiteCommand" | "DeclareCiteCommand*" => (b"mogggg", Always, Package("biblatex"), Opaque, Authoring),
    "graphicspath" => (b"m", GraphicsPaths, Any, Opaque, GraphicsPaths),
    "lstset" => (b"m", Listings, Any, Opaque, ListingsSet),
    "lstdefinestyle" => (b"omom", Listings, Any, Opaque, ListingsStyle),
}
