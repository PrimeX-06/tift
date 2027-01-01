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

pub fn fingerprint(config: &Config, in_memory: bool) -> Option<blake3::Hash> {
    let Config {
        docinput_listing: _,
        layout: _,
        lists: _,
        preamble: _,
        beamer: _,
        tikz,
        project,
        cache,
        indent: _,
        alignment: _,
        embedded: _,
        bibtex: _,
        code: _,
        math: _,
        trees,
        arguments: _,
        wrap: _,
        sentences: _,
        whitespace: _,
        comments: _,
        output: _,
        breaks,
        syntax: _,
        protect: _,
        replacements: _,
        files: _,
        extend: _,
        overrides: _,
        replacement_only,
    } = config;
    let mut hash = blake3::Hasher::new();
    hash.write_all(b"tift/project-analysis/v25\0").ok()?;
    serde_json::to_writer(
        &mut hash,
        &(
            in_memory.then_some((&project.mains, cache)),
            &project.encoding,
            &project.encodings,
            replacement_only,
            crate::source::dependencies::ReaderSettings::cache_key(config),
            trees.forest,
            tikz.enabled,
            tikz.paths,
            breaks.categories.keys().collect::<Vec<_>>(),
            breaks.rules.keys().collect::<Vec<_>>(),
        ),
    )
    .ok()?;
    Some(hash.finalize())
}
