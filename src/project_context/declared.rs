use super::{
    CompiledConfig, DeclarationVersions, FileImports, InferredSyntax, InputGraph, PreparedGraph,
    PreparedSource, ProjectCache, ProjectContext, RootResult, Sources,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

mod segments;

pub(super) const CHAPTER_KEY: u8 = 249;
const GRAPH_KEY: u8 = CHAPTER_KEY + 4;
use segments::{Edit, Layout, Refresh};

#[derive(Default)]
pub(super) struct PathProbe(Vec<(PathBuf, Option<PathBuf>)>);

impl PathProbe {
    pub(super) fn missing_candidates(&self) -> Option<impl Iterator<Item = &Path>> {
        self.0
            .iter()
            .all(|(_, target)| target.is_none())
            .then(|| self.0.iter().map(|(candidate, _)| candidate.as_path()))
    }

    pub(super) fn observe(&mut self, candidate: &Path, target: Option<&Path>) {
        self.0
            .push((candidate.to_owned(), target.map(Path::to_owned)));
    }
}

#[derive(Clone, Default)]
pub(super) struct PathReads {
    committed: BTreeMap<PathBuf, Option<PathBuf>>,
    conflicted: bool,
}

impl PathReads {
    pub(super) fn commit(&mut self, probe: PathProbe) {
        for (candidate, target) in probe.0 {
            if let Some(prior) = self.committed.get(&candidate) {
                self.conflicted |= prior != &target;
            } else {
                self.committed.insert(candidate, target);
            }
        }
    }

    fn snapshot(&self) -> Option<BTreeMap<PathBuf, Option<PathBuf>>> {
        (!self.conflicted).then(|| self.committed.clone())
    }
}

mod digest {
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(
        value: &blake3::Hash,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(value.to_hex().as_str())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<blake3::Hash, D::Error> {
        let value = <&str>::deserialize(deserializer)?;
        blake3::Hash::from_hex(value).map_err(serde::de::Error::custom)
    }
}

#[derive(Serialize, Deserialize)]
struct FileRead {
    path: PathBuf,
    #[serde(with = "digest")]
    digest: blake3::Hash,
    #[serde(skip_serializing_if = "Option::is_none")]
    explicit_encoding: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    decoded: Option<[u8; 32]>,
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    reads: Vec<FileRead>,
    probes: BTreeMap<PathBuf, Option<PathBuf>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    layout: Option<Layout>,
}

impl Manifest {
    fn capture<'a>(
        context: &ProjectContext,
        paths: impl IntoIterator<Item = &'a PathBuf>,
        mut decoded: BTreeMap<PathBuf, Option<[u8; 32]>>,
    ) -> Option<Self> {
        let sources = &context.sources;
        let reads = paths
            .into_iter()
            .map(|path| {
                let digest = sources.with_bytes(path, blake3::hash).ok()?;
                let recorded = decoded.remove(path);
                let decoded = if sources.buffer.get() == Some(path) {
                    let input = sources.read(path).ok()?;
                    let actual = blake3::hash(input.text.as_bytes()).into();
                    if recorded.is_some_and(|prior| prior != Some(actual)) {
                        return None;
                    }
                    Some(actual)
                } else {
                    recorded.flatten()
                };
                Some(FileRead {
                    path: path.clone(),
                    digest,
                    explicit_encoding: sources.explicit_encoding(path).map(str::to_owned),
                    decoded,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        if !decoded.is_empty()
            || reads.is_empty()
            || sources
                .buffer
                .get()
                .is_some_and(|path| !reads.iter().any(|read| read.path == *path))
        {
            return None;
        }
        let probes = context.path_reads.snapshot()?;
        Some(Self {
            reads,
            probes,
            layout: None,
        })
    }

    fn load<Value: serde::de::DeserializeOwned>(
        cache: &ProjectCache,
        key: &str,
        sources: &Sources,
        replay: Option<&mut Replay>,
    ) -> Option<(Value, Option<Refresh>)> {
        let mut refresh = None;
        let root = replay.is_none();
        let value = cache.validated(key, |mut manifest: Self| {
            let edits = manifest.validate(sources, replay)?;
            if !edits.is_empty() || root && manifest.layout.is_some() {
                refresh = Some(Refresh { manifest, edits });
            }
            Some(())
        })?;
        Some((value, refresh))
    }

    fn validate(
        &mut self,
        sources: &Sources,
        replay: Option<&mut Replay>,
    ) -> Option<BTreeMap<usize, Edit>> {
        if self.reads.is_empty() {
            return None;
        }
        let mut resolver = ProjectContext::default();
        for (path, target) in &self.probes {
            let actual = if sources.contains(path).ok()? {
                Some(path.clone())
            } else {
                let normalized = resolver.normalized_path(path).ok()?;
                (sources.contains(&normalized).ok()? || normalized.is_file()).then_some(normalized)
            };
            if &actual != target {
                return None;
            }
        }
        let mut pending = Vec::new();
        let mut batch = None;
        let layout = self.layout.as_ref();
        for (file, read) in self.reads.iter().enumerate() {
            if read.explicit_encoding.as_deref() != sources.explicit_encoding(&read.path) {
                return None;
            }
            let buffer = if sources.buffer.get() == Some(&read.path) {
                Some((sources.read(&read.path).ok()?, read.decoded?))
            } else {
                None
            };
            let valid = sources.with_bytes(&read.path, |bytes| {
                let digest = blake3::hash(bytes);
                if digest == read.digest {
                    return buffer.as_ref().is_none_or(|(input, decoded)| {
                        if std::ptr::eq(input.text.as_bytes(), bytes) {
                            digest.as_bytes() == decoded
                        } else {
                            blake3::hash(input.text.as_bytes()).as_bytes() == decoded
                        }
                    });
                }
                if read.explicit_encoding.is_some() {
                    return false;
                }
                if let Some((input, decoded)) = &buffer {
                    if !input.is_utf8()
                        || input.text.as_bytes() != bytes
                        || read.digest.as_bytes() != decoded
                    {
                        return false;
                    }
                } else if sources.buffer.get().is_some() {
                    return false;
                }
                let Some(layout) = layout else {
                    return false;
                };
                let edits = batch.get_or_insert_with(|| layout.batch(self.reads.len()));
                if edits.stage(file, bytes).is_none() {
                    return false;
                }

                pending.push((file, digest));
                true
            });
            if !valid.unwrap_or(false) {
                if let Some(replay) = replay {
                    let earliest = pending.first().map_or(file, |&(index, _)| index);
                    replay.changed = Some(self.reads[earliest].path.clone());
                }
                return None;
            }
        }
        let Some(batch) = batch else {
            return Some(BTreeMap::new());
        };
        let Some(edits) = batch.finish() else {
            if let Some(replay) = replay {
                replay.changed = Some(self.reads[pending.first()?.0].path.clone());
            }
            return None;
        };
        for (file, digest) in pending {
            let read = &mut self.reads[file];
            read.digest = digest;
            if read.decoded.is_some() {
                read.decoded = Some(digest.into());
            }
        }
        Some(edits)
    }
}

pub(super) fn restore(
    cache: &mut ProjectCache,
    sources: &Sources,
    selection: &[blake3::Hash],
) -> Option<PreparedGraph> {
    let key = cache.key(GRAPH_KEY, selection);
    let (mut graph, mut refresh) = Manifest::load::<PreparedGraph>(cache, &key, sources, None)?;
    graph.fingerprint = Some(if let Some(plan) = &mut refresh {
        plan.apply(sources, Some(&mut graph))?
    } else {
        blake3::hash(graph.source.as_bytes())
    });
    if !graph.source.valid_offsets()
        || graph.files.values().any(|state| {
            !graph.source.is_char_boundary(state.end) || !state.imports.valid_for(&graph.versions)
        })
        || graph
            .preamble_end
            .is_some_and(|end| !graph.source.is_char_boundary(end))
    {
        return None;
    }
    graph.cache_status = match refresh {
        Some(plan) if !plan.edits.is_empty() && sources.buffer.get().is_some() => "buffer",
        Some(plan) if !plan.edits.is_empty() => {
            if publish_graph(cache, key, &plan.manifest, &mut graph) {
                "updated"
            } else {
                "not stored"
            }
        }
        _ => "hit",
    };
    Some(graph)
}

#[derive(Default)]
pub(super) struct Replay {
    order: BTreeMap<PathBuf, usize>,
    changed: Option<PathBuf>,
    layout: Option<Layout>,
    bindings: segments::Bindings,
}

impl Replay {
    fn capture(
        self,
        context: &ProjectContext,
        tape: &super::SourceTape,
        decoded: BTreeMap<PathBuf, Option<[u8; 32]>>,
    ) -> Option<Manifest> {
        let mut manifest = Manifest::capture(context, self.paths(), decoded)?;
        manifest.layout = self
            .layout
            .and_then(|layout| layout.seal(&manifest.reads, &context.sources, tape));
        Some(manifest)
    }

    pub(super) fn enter(&mut self, path: &Path) {
        self.reach(path);
        let next = self.order.len();
        self.order.entry(path.to_owned()).or_insert(next);
    }

    fn paths(&self) -> impl Iterator<Item = &PathBuf> {
        let mut paths = vec![None; self.order.len()];
        for (path, &order) in &self.order {
            paths[order] = Some(path);
        }
        paths.into_iter().flatten()
    }

    pub(super) fn reach(&mut self, path: &Path) {
        if self.changed.as_deref() == Some(path) {
            self.changed = None;
        }
    }

    pub(super) const fn needs_scan(&self) -> bool {
        self.changed.is_none()
    }
}

#[derive(Serialize, Deserialize)]
struct Chapter {
    options: InferredSyntax,
    imports: FileImports,
    versions: DeclarationVersions,
    fingerprint: [u8; 32],
    label: Option<String>,
}

pub(super) fn restore_chapter(
    cache: &mut ProjectCache,
    key: &str,
    sources: &Sources,
    base: &Arc<CompiledConfig>,
    replay: &mut Replay,
    path: &Path,
) -> Option<RootResult> {
    let (mut saved, refresh) = Manifest::load::<Chapter>(cache, key, sources, Some(replay))?;
    if !saved.imports.valid_for(&saved.versions) {
        return None;
    }
    if let Some(mut refresh) = refresh {
        refresh.remap_chapter(path, &mut saved.imports)?;
        saved.fingerprint = refresh.apply(sources, None)?.into();
        if sources.buffer.get().is_none()
            && cache.publish(key.to_owned(), &refresh.manifest, &saved)
        {
            cache.flush();
        }
    }
    let config = saved
        .options
        .into_semantics()
        .compile(base, Some(saved.imports.view(&saved.versions)))
        .ok()?;
    Some(RootResult::Chapter(
        PreparedSource {
            config,
            input_graph: Some(saved.fingerprint.into()),
        },
        saved.label,
    ))
}

pub(super) fn store_chapter(
    graph: &mut InputGraph,
    context: &ProjectContext,
    path: &Path,
    key: String,
    fingerprint: blake3::Hash,
) -> Option<()> {
    let state = graph.files.get(path)?;
    let options = state.options.get()?;
    let manifest =
        std::mem::take(&mut graph.replay).capture(context, &graph.source, BTreeMap::new())?;
    let saved = Chapter {
        options: InferredSyntax::from_domains(options.engine, &options.syntax, &options.protect),
        imports: state.imports.clone(),
        versions: std::mem::take(&mut graph.timeline.versions),
        fingerprint: fingerprint.into(),
        label: graph.input_labels.get(path).cloned().flatten(),
    };
    graph
        .cache
        .as_mut()?
        .publish(key, &manifest, &saved)
        .then_some(())
}

pub(super) fn store(
    cache: &mut ProjectCache,
    context: &ProjectContext,
    graph: &mut PreparedGraph,
    decoded: BTreeMap<PathBuf, Option<[u8; 32]>>,
    replay: Replay,
    selection: &[blake3::Hash],
) -> bool {
    let Some(manifest) = replay.capture(context, &graph.source, decoded) else {
        return false;
    };
    publish_graph(cache, cache.key(GRAPH_KEY, selection), &manifest, graph)
}

fn publish_graph(
    cache: &mut ProjectCache,
    key: String,
    manifest: &Manifest,
    graph: &mut PreparedGraph,
) -> bool {
    let omitted = manifest
        .layout
        .is_some()
        .then(|| std::mem::take(&mut graph.source.full));
    let saved = cache.publish(key, manifest, graph);
    if let Some(text) = omitted {
        graph.source.full = text;
    }
    saved && cache.flush().is_some()
}

pub(super) mod files {
    use super::super::{FileImports, FileState, InferredSyntax};
    use serde::{Deserialize, Serialize};
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::{Arc, OnceLock};

    pub fn serialize<S: serde::Serializer>(
        files: &HashMap<PathBuf, FileState>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let mut table = Vec::new();
        let mut indices = HashMap::new();
        let entries: Vec<_> = files
            .iter()
            .map(|(path, file)| {
                let options = file.options.get().map(|options| {
                    *indices.entry(options.as_ref()).or_insert_with(|| {
                        let index = table.len();
                        table.push(InferredSyntax::from_domains(
                            options.engine,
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
                        options: options.map_or_else(OnceLock::new, OnceLock::from),
                        imports,
                    },
                ))
            })
            .collect()
    }
}
