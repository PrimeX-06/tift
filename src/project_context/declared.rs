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

pub(super) mod options {
    use super::super::{Config, InferredSyntax};
    use serde::{Deserialize, Serialize};
    use std::sync::Arc;

    #[expect(
        clippy::ref_option,
        reason = "Serde passes the optional manifest field by reference to its serialize_with callback."
    )]
    pub fn serialize<S: serde::Serializer>(
        options: &Option<Arc<Config>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        options
            .as_deref()
            .map(InferredSyntax::from_config)
            .serialize(serializer)
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Arc<Config>>, D::Error> {
        Ok(Option::<InferredSyntax>::deserialize(deserializer)?
            .map(|options| Arc::new(options.apply(&Config::default()))))
    }
}
