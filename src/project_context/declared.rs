use super::{PreparedGraph, ProjectCache, ProjectContext, Sources, absolute};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize)]
struct Manifest {
    decoded: BTreeMap<PathBuf, Option<[u8; 32]>>,
    hashes: BTreeMap<PathBuf, String>,
    probes: BTreeMap<PathBuf, Option<PathBuf>>,
}

fn digest(sources: &Sources, path: &Path) -> Option<String> {
    sources
        .with_bytes(path, |bytes| blake3::hash(bytes).to_hex().to_string())
        .ok()
}

pub(super) fn restore(
    cache: &ProjectCache,
    sources: &Sources,
    selection: &[blake3::Hash],
) -> Option<PreparedGraph> {
    let manifest: Manifest = cache.get(&cache.key(232, selection))?;
    if let Some(path) = sources.buffer.get()
        && let Some(expected) = manifest.decoded.get(path)
    {
        let buffer = sources.read(path).ok()?;
        if expected.as_ref() != Some(blake3::hash(buffer.text.as_bytes()).as_bytes()) {
            return None;
        }
    }
    for (path, target) in manifest.probes {
        let resolved = if sources.buffer.get() == Some(&path) {
            Some(path.clone())
        } else {
            fs::canonicalize(&path)
                .ok()
                .filter(|file| file.is_file())
                .map(|file| absolute(&file, Path::new("")))
        };
        if resolved != target {
            return None;
        }
    }
    for (path, expected) in manifest.hashes {
        if digest(sources, &path)? != expected {
            return None;
        }
    }
    let mut graph: PreparedGraph = cache.get(&cache.key(233, selection))?;
    graph.fingerprint = Some(blake3::hash(graph.source.as_bytes()));
    graph.cache_status = "hit";
    Some(graph)
}

pub(super) fn store(
    cache: &mut ProjectCache,
    context: &ProjectContext,
    graph: &PreparedGraph,
    decoded: BTreeMap<PathBuf, Option<[u8; 32]>>,
    selection: &[blake3::Hash],
) -> bool {
    let Some(hashes) = graph
        .files
        .keys()
        .map(|path| Some((path.clone(), digest(&context.sources, path)?)))
        .collect()
    else {
        return false;
    };
    let probes = {
        let Ok(paths) = context.input_paths.lock() else {
            return false;
        };
        paths.clone()
    }
    .into_iter()
    .collect();
    let manifest = Manifest {
        decoded,
        hashes,
        probes,
    };
    let graph_key = cache.key(233, selection);
    let manifest_key = cache.key(232, selection);
    if !cache.replace(graph_key.clone(), graph)
        || !cache.replace(manifest_key, &manifest)
        || !cache.contains(&graph_key)
    {
        return false;
    }
    cache.flush().is_some()
}

pub(super) mod files {
    use super::super::{FileImports, FileState, InferredSyntax};
    use serde::{Deserialize, Serialize};
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::Arc;

    pub fn serialize<S: serde::Serializer>(
        files: &HashMap<PathBuf, FileState>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let mut table = Vec::new();
        let mut indices = HashMap::new();
        let entries: Vec<_> = files
            .iter()
            .map(|(path, file)| {
                let options = file.options.as_ref().map(|options| {
                    *indices
                        .entry((&options.syntax, &options.protect))
                        .or_insert_with(|| {
                            let index = table.len();
                            table.push(InferredSyntax::from_domains(
                                &options.syntax,
                                &options.protect,
                            ));
                            index
                        })
                });
                (path, file.end, options, &file.imports)
            })
            .collect();
        (table, entries).serialize(serializer)
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<HashMap<PathBuf, FileState>, D::Error> {
        type Entry = (PathBuf, usize, Option<usize>, FileImports);
        let (table, entries) = <(Vec<InferredSyntax>, Vec<Entry>)>::deserialize(deserializer)?;
        let table: Vec<_> = table
            .into_iter()
            .map(|options| Arc::new(options.into_semantics()))
            .collect();
        entries
            .into_iter()
            .map(|(path, end, index, imports)| {
                let options = index
                    .map(|index| {
                        table.get(index).cloned().ok_or_else(|| {
                            serde::de::Error::custom("invalid project options index")
                        })
                    })
                    .transpose()?;
                Ok((
                    path,
                    FileState {
                        end,
                        options,
                        imports,
                    },
                ))
            })
            .collect()
    }
}
