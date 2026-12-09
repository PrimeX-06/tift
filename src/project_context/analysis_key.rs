use super::Config;
use std::io::Write;

/// Shared by the root graph memo and its disk checkpoints. The exhaustive
/// destructuring makes new author settings an explicit keying decision.
/// Indentation and output endings are consumed only when rendering a file.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProjectAnalysisKey {
    Digest(blake3::Hash),
    Instance(usize),
}

pub fn fingerprint(config: &Config, include_mains: bool) -> Option<blake3::Hash> {
    let Config {
        docinput_listing,
        project,
        cache,
        indent: _,
        alignment,
        embedded: _,
        bibtex,
        code,
        math,
        trees,
        arguments,
        wrap,
        sentences,
        whitespace,
        comments,
        output: _,
        breaks,
        syntax,
        protect,
        replacements,
        files,
        extend,
        overrides,
        replacement_only,
    } = config;
    let mut hash = blake3::Hasher::new();
    hash.write_all(b"tift/project-analysis/v1\0").ok()?;
    let mains = project.mains.as_ref().filter(|_| include_mains);
    // Runtime syntax fields have #[serde(skip)] in author TOML. They are
    // material for project analysis, including manual-specific entry events.
    serde_json::to_writer(
        &mut hash,
        &(
            (
                docinput_listing,
                mains,
                &project.encoding,
                &project.encodings,
                cache,
            ),
            (
                alignment, bibtex, code, math, trees, arguments, wrap, sentences,
            ),
            (
                whitespace,
                comments,
                breaks,
                syntax,
                protect,
                replacements,
                files,
                extend,
                overrides,
                replacement_only,
            ),
            (
                &syntax.inferred_environment_aliases,
                &syntax.environment_alias_events,
                &syntax.inferred_environment_arguments,
                &syntax.environment_argument_events,
                &syntax.verbatim_environment_events,
                &syntax.package_load_events,
                &syntax.project_document_end,
                &syntax.entry_short_verbs,
                &syntax.command_import_events,
                &syntax.column_import_events,
            ),
        ),
    )
    .ok()?;
    Some(hash.finalize())
}
