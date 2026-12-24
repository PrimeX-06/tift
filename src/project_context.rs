use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::config::{ProjectConfig, ProjectDocumentEnd, ProtectConfig, SyntaxConfig};
use crate::syntax::{self, TokenKind};
use crate::{CompiledConfig, Config, FileKind};
use ignore::WalkBuilder;

use super::config_io::absolute;
use super::project_cache::ProjectCache;
use super::source_encoding::{Codec, EncodingProbe, OriginalBytes, SourceFile};
mod telemetry;
use telemetry::{ProjectMetrics, ProjectReports, ProjectTrace};

mod protection_run;
use protection_run::ProtectionRun;
mod dynamic_inputs;

pub mod analysis_key;
pub use analysis_key::ProjectAnalysisKey;
mod declared;

mod standalone;

const LARGE_PROJECT_PREFIX: usize = 32 * 1024;
const MAX_INPUT_DEPTH: usize = 128;
const MAX_SIBLING_LIST_FILES: usize = 256;
const MAX_SIBLING_LIST_FILE_BYTES: u64 = 512 * 1024;
const MAX_SIBLING_LIST_BYTES: u64 = 4 * 1024 * 1024;
const SOURCE_WINDOW_BYTES: usize = 16 * 1024 * 1024;
const SOURCE_WINDOW_SLOTS: usize = 64;

enum StoredSource {
    Decoded(Arc<SourceFile>),
    Undecodable { error: String, bytes: OriginalBytes },
}

impl StoredSource {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Decoded(file) => file.original_bytes(),
            Self::Undecodable { bytes, .. } => bytes.as_slice(),
        }
    }

    const fn file(&self) -> Result<&Arc<SourceFile>, &String> {
        match self {
            Self::Decoded(source) => Ok(source),
            Self::Undecodable { error, .. } => Err(error),
        }
    }

    fn shared_bytes(&self) -> OriginalBytes {
        match self {
            Self::Decoded(source) => source.shared_bytes(),
            Self::Undecodable { bytes, .. } => bytes.clone(),
        }
    }
}

#[derive(Default)]
struct EncodingSlots {
    inherited: OnceLock<Result<Arc<SourceFile>, String>>,
    import: OnceLock<Arc<ImportSource>>,
}

#[derive(Default)]
struct SourceSlot {
    primary: OnceLock<Result<StoredSource, String>>,
    probe: OnceLock<EncodingProbe>,
    encodings: Mutex<HashMap<Codec, Arc<EncodingSlots>>>,
    touched: AtomicUsize,
}

impl SourceSlot {
    fn get(&self) -> Option<&Result<StoredSource, String>> {
        self.primary.get()
    }

    fn load(&self, path: &Path, sources: &Sources) -> Result<&StoredSource, String> {
        self.primary
            .get_or_init(|| self.read_disk(path, sources))
            .as_ref()
            .map_err(Clone::clone)
    }

    fn read_disk(&self, path: &Path, sources: &Sources) -> Result<StoredSource, String> {
        if sources.trace {
            eprintln!("trace: project-read: {}", path.display());
        }
        let bytes = fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
        if let Some(window) = &sources.window {
            window.verify(path, &bytes)?;
        }
        let explicit = sources.explicit_encoding(path);
        let probe = self
            .probe
            .get_or_init(|| EncodingProbe::new(path, &bytes, explicit.is_none()));
        Ok(
            match SourceFile::decode_probed(path, bytes, None, explicit, probe) {
                Ok(source) => StoredSource::Decoded(Arc::new(source)),
                Err((error, bytes)) => StoredSource::Undecodable {
                    error: format!("{}: {error}", path.display()),
                    bytes: OriginalBytes::Encoded(Arc::new(bytes)),
                },
            },
        )
    }

    fn decode(
        &self,
        path: &Path,
        sources: &Sources,
        inherited: Option<&str>,
    ) -> Result<Arc<SourceFile>, String> {
        let stored = self.load(path, sources)?;
        let primary = || stored.file().map(Arc::clone).map_err(Clone::clone);
        let Some(label) = inherited.filter(|_| {
            sources.explicit_encoding(path).is_none()
                && sources.buffer.get().is_none_or(|buffer| buffer != path)
        }) else {
            return primary();
        };
        let Some(probe) = self.probe.get() else {
            return primary();
        };
        let path_error = |error| format!("{}: {error}", path.display());
        let Some(codec) = probe.inherited(stored.bytes(), label).map_err(path_error)? else {
            return primary();
        };
        self.encoding_slots(codec)?
            .inherited
            .get_or_init(|| {
                SourceFile::decode_inherited(stored.shared_bytes(), codec, stored.file().ok())
                    .map_err(path_error)
            })
            .clone()
    }

    fn encoding_slots(&self, codec: Codec) -> Result<Arc<EncodingSlots>, String> {
        Ok(Arc::clone(
            self.encodings
                .lock()
                .map_err(|_| "source encoding index poisoned")?
                .entry(codec)
                .or_default(),
        ))
    }

    fn import(&self, source: &SourceFile) -> Result<Arc<ImportSource>, String> {
        Ok(Arc::clone(
            self.encoding_slots(source.codec())?.import.get_or_init(|| {
                Arc::new(ImportSource {
                    text: Arc::clone(&source.text),
                    candidates: input_candidates(&source.text).collect(),
                    may_contain_document_end: source.text.contains("document")
                        && source.text.contains(r"\end"),
                    document_end_index: OnceLock::new(),
                    loaders: OnceLock::new(),
                })
            }),
        ))
    }

    fn resident_bytes(&self) -> usize {
        let primary = match self.primary.get() {
            Some(Ok(StoredSource::Decoded(file))) if !file.is_utf8() => {
                file.original_bytes().len() + file.text.capacity()
            }
            Some(Ok(stored)) => stored.bytes().len(),
            _ => 0,
        };
        let Ok(encodings) = self.encodings.lock() else {
            return usize::MAX;
        };
        encodings.values().fold(primary, |total, slots| {
            let decoded = slots
                .inherited
                .get()
                .and_then(|entry| entry.as_ref().ok())
                .map_or(0, |file| file.text.capacity());
            let imports = slots.import.get().map_or(0, |source| {
                source.candidates.capacity() * size_of::<Input>()
                    + source
                        .candidates
                        .iter()
                        .map(|input| input.name.capacity())
                        .sum::<usize>()
                    + source
                        .document_end_index
                        .get()
                        .map_or(0, |index| index.storage_bytes())
            });
            total.saturating_add(decoded).saturating_add(imports)
        })
    }
}

type RootSlot = Arc<OnceLock<Result<Arc<PreparedGraph>, String>>>;

/// A selected file and all of its importers see the same input, even when
/// different workers reach it at the same time.
#[derive(Default)]
struct Sources {
    trace: bool,
    explicit: Option<(String, HashSet<PathBuf>)>,
    buffer: OnceLock<PathBuf>,
    files: Mutex<HashMap<PathBuf, Arc<SourceSlot>>>,
    window: Option<SourceWindow>,
}

#[derive(Default)]
struct SourceWindow {
    clock: AtomicUsize,
    digests: Mutex<HashMap<PathBuf, blake3::Hash>>,
}

impl SourceWindow {
    fn verify(&self, path: &Path, bytes: &[u8]) -> Result<(), String> {
        let digest = blake3::hash(bytes);
        let mut digests = self
            .digests
            .lock()
            .map_err(|_| "source digest index poisoned")?;
        let expected = digests
            .get(path)
            .copied()
            .unwrap_or_else(|| *digests.entry(path.to_owned()).or_insert(digest));
        drop(digests);
        if expected != digest {
            return Err(format!(
                "{}: input changed during formatting; current content was preserved",
                path.display()
            ));
        }
        Ok(())
    }

    fn admit(slots: &mut HashMap<PathBuf, Arc<SourceSlot>>) {
        let mut bytes = slots.values().fold(0_usize, |total, slot| {
            total.saturating_add(slot.resident_bytes())
        });
        while slots.len() >= SOURCE_WINDOW_SLOTS || bytes > SOURCE_WINDOW_BYTES {
            let Some(slot) = slots
                .values()
                .filter(|slot| Arc::strong_count(slot) == 1)
                .min_by_key(|slot| slot.touched.load(Ordering::Relaxed))
            else {
                break;
            };
            let victim = slot.touched.load(Ordering::Relaxed);
            bytes = bytes.saturating_sub(slot.resident_bytes());
            slots.retain(|_, slot| slot.touched.load(Ordering::Relaxed) != victim);
        }
    }
}

/// These inputs depend on the decoded bytes only. Executed declarations and
/// active loader decisions still belong to the ordered root expansion.
struct ImportSource {
    text: Arc<String>,
    candidates: Vec<Input>,
    may_contain_document_end: bool,
    document_end_index: OnceLock<Arc<crate::layout::DocumentEndIndex>>,
    loaders: OnceLock<HashMap<usize, (String, usize)>>,
}

impl ImportSource {
    fn document_end_index(&self) -> (&Arc<crate::layout::DocumentEndIndex>, bool) {
        let mut initialized = false;
        let index = self.document_end_index.get_or_init(|| {
            initialized = true;
            Arc::new(crate::layout::document_end_candidates(&self.text))
        });
        (index, initialized)
    }

    fn loader_at(&self, start: usize) -> Option<&(String, usize)> {
        self.loaders
            .get_or_init(|| crate::source_model::SourceModel::loader_occurrences(&self.text))
            .get(&start)
    }
}

impl Sources {
    fn explicit_encoding(&self, path: &Path) -> Option<&str> {
        let (label, paths) = self.explicit.as_ref()?;
        paths.contains(path).then_some(label)
    }
    fn with_bytes<T>(&self, path: &Path, read: impl FnOnce(&[u8]) -> T) -> Result<T, String> {
        self.slot(path)?
            .load(path, self)
            .map(|stored| read(stored.bytes()))
    }
    fn slot(&self, path: &Path) -> Result<Arc<SourceSlot>, String> {
        let mut slots = self
            .files
            .lock()
            .map_err(|_| "source slot index poisoned")?;
        if let Some(slot) = slots.get(path) {
            if let Some(window) = &self.window {
                slot.touched.store(
                    window.clock.fetch_add(1, Ordering::Relaxed),
                    Ordering::Relaxed,
                );
            }
            return Ok(Arc::clone(slot));
        }
        if self.window.is_some() {
            SourceWindow::admit(&mut slots);
        }
        let slot = Arc::clone(slots.entry(path.to_owned()).or_default());
        if let Some(window) = &self.window {
            slot.touched.store(
                window.clock.fetch_add(1, Ordering::Relaxed),
                Ordering::Relaxed,
            );
        }
        drop(slots);
        Ok(slot)
    }

    fn read(&self, path: &Path) -> Result<Arc<SourceFile>, String> {
        self.slot(path)?.decode(path, self, None)
    }

    fn read_with_codec(&self, path: &Path, label: &str) -> Result<Arc<String>, String> {
        self.decoded(path, label)
            .map(|source| Arc::clone(&source.text))
    }

    fn decoded(&self, path: &Path, label: &str) -> Result<Arc<SourceFile>, String> {
        self.slot(path)?.decode(path, self, Some(label))
    }

    fn import(&self, path: &Path, codec: Option<&str>) -> Result<Arc<ImportSource>, String> {
        let slot = self.slot(path)?;
        let source = slot.decode(path, self, codec)?;
        slot.import(&source)
    }

    fn contains(&self, path: &Path) -> Result<bool, String> {
        Ok(self
            .files
            .lock()
            .map_err(|_| "source slot index poisoned")?
            .get(path)
            .and_then(|slot| slot.get())
            .is_some_and(Result::is_ok))
    }
}

/// Membership and cache outcome reported by project initialization.
pub struct MainInspection {
    pub(super) members: HashSet<PathBuf>,
    pub(super) cache_status: &'static str,
}

/// One dependency is built before its consumer documents enter the worker
/// queue.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ProjectDependency {
    Chapter,
    Standalone,
    Root(PathBuf),
    Siblings(PathBuf),
}

#[derive(Default)]
pub struct ProjectSnapshot {
    chapter_context: bool,
    chapter: OnceLock<(PreparedSource, Option<String>)>,
    declared: Mutex<HashMap<(ProjectAnalysisKey, PathBuf), RootSlot>>,
    analysis_keys: Mutex<HashMap<usize, (Arc<CompiledConfig>, ProjectAnalysisKey)>>,
    sources: Arc<Sources>,
    cache_enabled: bool,
    reports: Option<Box<ProjectReports>>,
}

impl ProjectSnapshot {
    pub(super) fn new(
        cache_enabled: bool,
        trace: bool,
        explicit: Option<(String, HashSet<PathBuf>)>,
    ) -> Self {
        Self {
            sources: Arc::new(Sources {
                trace,
                explicit,
                ..Default::default()
            }),
            cache_enabled,
            reports: trace.then(Box::default),
            ..Self::default()
        }
    }
    pub(super) const fn with_chapter_context(mut self, enabled: bool) -> Self {
        self.chapter_context = enabled;
        self
    }

    pub(super) fn with_source_window(mut self, enabled: bool) -> Self {
        if enabled {
            Arc::get_mut(&mut self.sources)
                .expect("unshared project source index")
                .window = Some(SourceWindow::default());
        }
        self
    }
    pub(super) fn report(&self) {
        if let Some(reports) = &self.reports {
            reports.report();
        }
    }
    pub(super) fn read(&self, path: &Path) -> Result<Arc<SourceFile>, String> {
        self.sources.read(path)
    }

    pub(super) fn read_configured(
        &self,
        path: &Path,
        config: &Config,
    ) -> Result<Arc<SourceFile>, String> {
        config.project.codec(path, None).map_or_else(
            || self.read(path),
            |label| self.sources.decoded(path, label),
        )
    }

    fn context(&self) -> ProjectContext {
        ProjectContext {
            sources: Arc::clone(&self.sources),
            ..Default::default()
        }
    }

    pub(super) fn select_file(
        &self,
        path: &Path,
        config: &Arc<CompiledConfig>,
    ) -> Result<(ProjectDependency, Arc<SourceFile>, Option<String>), String> {
        let input = self.read_configured(path, &config.config);
        let declared = config
            .config
            .project
            .mains
            .as_ref()
            .is_some_and(|mains| !mains.is_empty());
        let inputs = match &input {
            Ok(input) => ProjectInputs::scan(path, &input.text, config)?,
            Err(_) if declared => self.sources.with_bytes(path, |bytes| {
                ProjectInputs::scan(path, &String::from_utf8_lossy(bytes), config)
            })??,
            Err(error) => return Err(error.clone()),
        };
        let dependency = self.dependency(path, input.as_deref().ok(), config, inputs)?;
        if let Some((_, Some(label))) = self.chapter.get()
            && declared
            && config.config.project.codec(path, None) != Some(label)
        {
            return Ok((
                dependency,
                self.sources.decoded(path, label)?,
                Some(label.clone()),
            ));
        }
        if declared
            && let ProjectDependency::Root(root) = &dependency
            && root != path
            && let Some(Some(label)) = self.declared_graph(root, config)?.input_labels.get(path)
            && (input.is_err() || config.config.project.codec(path, None) != Some(label))
        {
            return Ok((
                dependency,
                self.sources.decoded(path, label)?,
                Some(label.clone()),
            ));
        }
        Ok((
            dependency,
            input?,
            config.config.project.codec(path, None).map(str::to_owned),
        ))
    }

    pub(super) fn read_selected(
        &self,
        path: &Path,
        codec: Option<&str>,
    ) -> Result<Arc<SourceFile>, String> {
        codec.map_or_else(
            || self.sources.read(path),
            |label| self.sources.decoded(path, label),
        )
    }

    pub(super) fn dependency(
        &self,
        path: &Path,
        decoded: Option<&SourceFile>,
        config: &Arc<CompiledConfig>,
        inputs: Option<ProjectInputs>,
    ) -> Result<ProjectDependency, String> {
        let Some(inputs) = inputs else {
            return Ok(ProjectDependency::Standalone);
        };
        let source = decoded.map_or("", |source| source.text.as_str());
        let mut resolver = self.context();
        resolver.project = config.config.project.clone();
        let root = resolver.resolve_root(path, inputs.root.as_deref(), config)?;
        if inputs.root.is_some() && self.reports.is_some() {
            eprintln!(
                "trace: {}: project root {} (TeX root comment)",
                path.display(),
                root.display()
            );
        }
        let mains = config.config.project.mains.as_deref().unwrap_or_default();
        if self.chapter_context
            && decoded.is_some()
            && FileKind::from_path(path) == Some(FileKind::Tex)
        {
            let roots = if inputs.root.is_some() && root != path {
                std::slice::from_ref(&root)
            } else if inputs.root.is_none() && !mains.iter().any(|main| main == path) {
                mains
            } else {
                &[]
            };
            if !roots.is_empty() {
                return self.chapter_dependency(
                    roots,
                    path,
                    config,
                    source,
                    inputs.root.is_some(),
                    !mains.is_empty(),
                );
            }
        }
        if inputs.root.is_none() && !mains.is_empty() {
            return self.declared_dependency(mains, path, config, source);
        }
        let codec = config.config.project.codec(path, None);
        if inputs.root.is_some() {
            if mains.is_empty() {
                self.sources.import(path, codec)?;
            }
            return Ok(ProjectDependency::Root(root));
        }
        if let Some(decoded) = decoded {
            let file = self.sources.slot(path)?.import(decoded)?;
            if resolver.has_inputs(path, &root, &file, config) {
                return Ok(ProjectDependency::Root(root));
            }
        }
        if syntax::ListEnvironmentDependencies::needed_for_source(source, &config.config.syntax) {
            return Ok(ProjectDependency::Siblings(
                path.parent().expect("absolute input").to_path_buf(),
            ));
        }
        Ok(ProjectDependency::Standalone)
    }

    fn chapter_dependency(
        &self,
        roots: &[PathBuf],
        path: &Path,
        config: &Arc<CompiledConfig>,
        source: &str,
        explicit_root: bool,
        all_members: bool,
    ) -> Result<ProjectDependency, String> {
        for main in roots {
            let selected = HashSet::from([path.to_owned()]);
            match self.run_root(
                main,
                config,
                selected,
                all_members,
                Some(path),
                &mut |_, _, _| {},
            )? {
                RootResult::Chapter(options, label) => {
                    self.chapter
                        .set((options, label))
                        .map_err(|_| "duplicate chapter query")?;
                    return Ok(ProjectDependency::Chapter);
                }
                RootResult::Complete(graph) => {
                    if graph.files.contains_key(path) || explicit_root {
                        let label = graph.input_labels.get(path).cloned().flatten();
                        let project = PreparedProject {
                            base: Arc::clone(config),
                            graph: Some(graph),
                            chapter_fingerprint: None,
                            compiled_states: CompiledStates::default(),
                            trace: self.reports.is_some(),
                        };
                        let prepared = project.for_source(path, source)?;
                        self.chapter
                            .set((prepared, label))
                            .map_err(|_| "duplicate chapter query")?;
                        return Ok(ProjectDependency::Chapter);
                    }
                    if graph.figures.contains(path) {
                        if self.reports.is_some() {
                            eprintln!(
                                "trace: {}: standalone figure referenced by {}; using figure preamble",
                                path.display(),
                                main.display()
                            );
                        }
                        return Ok(ProjectDependency::Root(path.to_owned()));
                    }
                }
            }
        }
        if source.contains("standalone")
            && self.document_class(path, config)? == Some(DocumentClass::Standalone)
        {
            return Ok(ProjectDependency::Root(path.to_owned()));
        }
        Ok(ProjectDependency::Standalone)
    }

    fn declared_dependency(
        &self,
        mains: &[PathBuf],
        path: &Path,
        config: &Arc<CompiledConfig>,
        source: &str,
    ) -> Result<ProjectDependency, String> {
        if mains.iter().any(|main| main == path) {
            return Ok(ProjectDependency::Root(path.to_owned()));
        }
        for main in mains {
            let graph = self.declared_graph(main, config)?;
            if graph.files.contains_key(path) {
                if self.reports.is_some() {
                    eprintln!(
                        "trace: {}: project root {} (first reachable declared main)",
                        path.display(),
                        main.display()
                    );
                }
                return Ok(ProjectDependency::Root(main.clone()));
            }
            if graph.figures.contains(path) {
                if self.reports.is_some() {
                    eprintln!(
                        "trace: {}: standalone figure referenced by {}; using figure preamble",
                        path.display(),
                        main.display()
                    );
                }
                return Ok(ProjectDependency::Root(path.to_owned()));
            }
        }
        if source.contains("standalone")
            && source.contains("\\documentclass")
            && self.document_class(path, config)? == Some(DocumentClass::Standalone)
        {
            return Ok(ProjectDependency::Root(path.to_owned()));
        }
        Ok(ProjectDependency::Standalone)
    }

    pub(super) fn build(
        &self,
        dependency: &ProjectDependency,
        base: Arc<CompiledConfig>,
        selected: HashSet<PathBuf>,
    ) -> Result<PreparedProject, String> {
        self.build_inner(dependency, base, selected, None)
    }

    pub(super) fn build_streaming(
        &self,
        dependency: &ProjectDependency,
        base: Arc<CompiledConfig>,
        selected: HashSet<PathBuf>,
        ready: &mut dyn FnMut(&Path, Arc<CompiledConfig>),
    ) -> Result<PreparedProject, String> {
        self.build_inner(dependency, base, selected, Some(ready))
    }

    pub(super) fn group_key(
        &self,
        dependency: &ProjectDependency,
        base: &Arc<CompiledConfig>,
    ) -> ProjectAnalysisKey {
        let identity = Arc::as_ptr(base) as usize;
        if !matches!(dependency, ProjectDependency::Root(_)) {
            return ProjectAnalysisKey::Instance(identity);
        }
        self.analysis_key(base)
    }

    fn analysis_key(&self, base: &Arc<CompiledConfig>) -> ProjectAnalysisKey {
        let identity = Arc::as_ptr(base) as usize;
        let Ok(mut keys) = self.analysis_keys.lock() else {
            return ProjectAnalysisKey::Instance(identity);
        };
        keys.entry(identity)
            .or_insert_with(|| {
                let key = analysis_key::fingerprint(&base.config, true).map_or(
                    ProjectAnalysisKey::Instance(identity),
                    ProjectAnalysisKey::Digest,
                );
                (Arc::clone(base), key)
            })
            .1
    }

    fn declared_graph(
        &self,
        root: &Path,
        base: &Arc<CompiledConfig>,
    ) -> Result<Arc<PreparedGraph>, String> {
        let key = (self.analysis_key(base), root.to_owned());
        let slot = Arc::clone(
            self.declared
                .lock()
                .map_err(|_| "declared graph index poisoned")?
                .entry(key)
                .or_default(),
        );
        slot.get_or_init(|| self.root_graph(root, base, HashSet::new(), true, &mut |_, _, _| {}))
            .clone()
    }

    pub(super) fn inspect_main(
        &self,
        path: &Path,
        config: &Arc<CompiledConfig>,
    ) -> Result<MainInspection, String> {
        let graph = self.declared_graph(path, config)?;
        Ok(MainInspection {
            members: graph.files.keys().chain(&graph.figures).cloned().collect(),
            cache_status: graph.cache_status,
        })
    }

    pub(super) fn document_class(
        &self,
        path: &Path,
        config: &CompiledConfig,
    ) -> Result<Option<DocumentClass>, String> {
        let file = match self.read_configured(path, &config.config) {
            Ok(file) => file,
            Err(error) => {
                let possible = self.sources.with_bytes(path, |bytes| {
                    bytes.contains(&0) || memchr::memmem::find(bytes, b"\\documentclass").is_some()
                })?;
                return if possible { Err(error) } else { Ok(None) };
            }
        };
        if !file.text.contains("\\documentclass") {
            return Ok(None);
        }
        let parsed =
            literal_inputs_with_syntax(&file.text, &config.config, config.compiled_syntax())?;
        Ok(parsed.document_class)
    }

    fn build_inner(
        &self,
        dependency: &ProjectDependency,
        mut base: Arc<CompiledConfig>,
        selected: HashSet<PathBuf>,
        mut ready: Option<&mut FileReady<'_>>,
    ) -> Result<PreparedProject, String> {
        let compiled_states = CompiledStates::default();
        let mut chapter_fingerprint = None;
        let graph = match dependency {
            ProjectDependency::Chapter => {
                let (config, _) = self
                    .chapter
                    .get()
                    .expect("chapter dependency is recorded after preparation");
                base = Arc::clone(&config.config);
                chapter_fingerprint = config.input_graph;
                None
            }
            ProjectDependency::Root(root)
                if base
                    .config
                    .project
                    .mains
                    .as_ref()
                    .is_some_and(|mains| !mains.is_empty()) =>
            {
                Some(self.declared_graph(root, &base)?)
            }
            ProjectDependency::Root(root) => Some(self.root_graph(
                root,
                &base,
                selected,
                false,
                &mut |path, state, versions| {
                    if let Some(ready) = ready.as_mut()
                        && let Some(options) = &state.options
                        && let Ok(config) =
                            compiled_states.resolve(&base, options, Some((state, versions)))
                    {
                        ready(path, config);
                    }
                },
            )?),
            ProjectDependency::Siblings(directory) => {
                let mut context = self.context();
                context.project = base.config.project.clone();
                base = context.sibling_lists(directory, base)?;
                None
            }
            ProjectDependency::Standalone => None,
        };
        Ok(PreparedProject {
            base,
            graph,
            chapter_fingerprint,
            compiled_states,
            trace: self.reports.is_some(),
        })
    }

    fn root_graph(
        &self,
        root: &Path,
        base: &Arc<CompiledConfig>,
        selected: HashSet<PathBuf>,
        all_members: bool,
        ready: &mut dyn FnMut(&Path, &FileState, &DeclarationVersions),
    ) -> Result<Arc<PreparedGraph>, String> {
        match self.run_root(root, base, selected, all_members, None, ready)? {
            RootResult::Complete(graph) => Ok(graph),
            RootResult::Chapter(..) => unreachable!("full project requested"),
        }
    }

    fn run_root(
        &self,
        root: &Path,
        base: &Arc<CompiledConfig>,
        selected: HashSet<PathBuf>,
        all_members: bool,
        chapter: Option<&Path>,
        ready: &mut dyn FnMut(&Path, &FileState, &DeclarationVersions),
    ) -> Result<RootResult, String> {
        let mut context = self.context();
        context.project = base.config.project.clone();
        let cache_enabled = self.cache_enabled && base.config.cache.enabled;
        let selected_cache_key = (cache_enabled
            && !all_members
            && self.sources.buffer.get().is_none()
            && selected.len() == 1)
            .then(|| selected.iter().next())
            .flatten()
            .filter(|path| path.as_path() != root)
            .map(|path| blake3::hash(path.as_os_str().as_encoded_bytes()));
        let mut graph = InputGraph {
            all_members,
            lazy_children: chapter.is_some(),
            selected,
            metrics: self.reports.as_ref().map(|_| ProjectMetrics::default()),
            trace: self.reports.as_ref().map(|_| Box::new(ProjectTrace::new())),
            ..Default::default()
        };
        if cache_enabled && chapter.is_none() && (all_members || selected_cache_key.is_some()) {
            graph.cache_complete_graph = true;
            graph.cache = ProjectCache::open(root, &base.config);
            if let Some(saved) = graph.cache.as_ref().and_then(|cache| {
                declared::restore(cache, &context.sources, selected_cache_key.as_slice())
            }) {
                return Ok(RootResult::Complete(Arc::new(saved)));
            }
        } else if cache_enabled {
            graph.cache_root = Some(root.to_owned());
            graph.cache_base = Some(Arc::clone(base));
        }
        let source = self
            .sources
            .import(root, base.config.project.codec(root, None))?;
        let chapter_config = context.expand_root(root, source, base, &mut graph, chapter, ready)?;
        let fingerprint = cache_enabled.then(|| graph.full_hash.of(&graph.source));
        if let Some(options) = chapter_config {
            let path = chapter.expect("only a chapter query can return chapter options");
            if let Some(reports) = &self.reports {
                reports.finish(root, &mut graph);
                eprintln!("trace: chapter-ready: {}", path.display());
            }
            if let Some(cache) = graph.cache.as_ref() {
                cache.flush();
            }
            return Ok(RootResult::Chapter(
                PreparedSource {
                    config: options,
                    input_graph: fingerprint,
                },
                graph.input_labels.remove(path).flatten(),
            ));
        }
        let mut cache = graph.cache.take();
        if let Some(reports) = &self.reports {
            reports.finish(root, &mut graph);
        }
        let mut prepared = PreparedGraph {
            root: root.to_owned(),
            figures: graph.figures,
            input_labels: graph.input_labels,
            source: graph.source,
            files: graph.files,
            versions: graph.versions,
            preamble_end: graph.preamble_end,
            fingerprint,
            cache_status: "disabled",
        };
        if let Some(cache) = &mut cache {
            if chapter.is_none()
                && (all_members
                    || selected_cache_key.is_some()
                        && prepared.source.len() >= LARGE_PROJECT_PREFIX)
                && self.sources.buffer.get().is_none()
            {
                prepared.cache_status = if declared::store(
                    cache,
                    &context,
                    &prepared,
                    graph.decoded_hashes,
                    selected_cache_key.as_slice(),
                ) {
                    "stored"
                } else {
                    "not stored"
                };
            } else if !all_members {
                cache.flush();
            }
        }
        Ok(RootResult::Complete(Arc::new(prepared)))
    }
}

impl ProjectContext {
    fn expand_root(
        &mut self,
        root: &Path,
        source: Arc<ImportSource>,
        base: &Arc<CompiledConfig>,
        graph: &mut InputGraph,
        chapter: Option<&Path>,
        ready: &mut dyn FnMut(&Path, &FileState, &DeclarationVersions),
    ) -> Result<Option<Arc<CompiledConfig>>, String> {
        let forecast = Arc::new(OnceLock::new());
        let parallel = chapter.is_none()
            && rayon::current_thread_index().is_some()
            && rayon::current_num_threads() >= 3;
        let predict = parallel
            && !graph.all_members
            && base.config.project.encoding.is_none()
            && base.config.project.encodings.is_empty()
            && source.candidates.len() >= 8
            && !graph
                .cache
                .as_ref()
                .is_some_and(ProjectCache::has_saved_entries)
            && (graph.cache_root.is_none() || ProjectCache::absent(root, &base.config));
        let reader = base.config.for_declaration_reader();
        let predict_config = &reader;
        let traced = graph.trace.is_some();
        let predict = predict.then(|| {
            let selected = graph.selected.clone();
            let mut planner = self.clone();
            let predictor_source = Arc::clone(&source);
            move || {
                let started = traced.then(Instant::now);
                let run = crate::cli::recover_panic(|| {
                    ProtectionRun::predict(
                        root,
                        &predictor_source,
                        &selected,
                        predict_config,
                        &mut planner,
                    )
                })
                .ok()
                .flatten();
                if let Some(start) = started {
                    eprintln!(
                        "trace: project-prediction: elapsed={:.3} ms",
                        start.elapsed().as_secs_f64() * 1000.0
                    );
                }
                run
            }
        });
        let mut chapter_config = None;
        let expand = |schedule: Option<&dyn Fn(Arc<ProtectionRun>)>, forecast| {
            graph.forecast = forecast;
            let result = self.expand_inputs(
                root,
                source,
                (base, &reader),
                graph,
                schedule,
                &mut |path, state, versions| {
                    if chapter == Some(path)
                        && let Some(options) = &state.options
                    {
                        chapter_config = CompiledStates::default()
                            .resolve(base, options, Some((state, versions)))
                            .ok();
                    }
                    ready(path, state, versions);
                    chapter_config.is_some()
                },
            );
            if let Some(forecast) = &graph.forecast {
                let _ = forecast.set(None);
            }
            graph.take_forecast();
            if let Some(run) = &graph.protection_run {
                run.cancel();
            }
            result
        };
        if parallel {
            rayon::in_place_scope_fifo(|scope| {
                let has_prediction = predict.is_some();
                if let Some(mut predict) = predict {
                    let publication = Arc::clone(&forecast);
                    scope.spawn_fifo(move |_| {
                        let plan = predict();
                        if publication.set(plan.clone()).is_ok()
                            && let Some(run) = plan
                        {
                            run.fill();
                        }
                    });
                }
                expand(
                    Some(&|run| scope.spawn_fifo(move |_| run.fill())),
                    has_prediction.then_some(forecast),
                )
            })?;
        } else {
            expand(None, None)?;
        }
        Ok(chapter_config)
    }
}

impl ProjectSnapshot {
    pub(super) fn prepare_buffer(
        &self,
        path: &Path,
        input: &Arc<SourceFile>,
        config: Arc<CompiledConfig>,
        inputs: Option<ProjectInputs>,
    ) -> Result<PreparedSource, String> {
        let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
        let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
        let path = absolute(&canonical, &cwd);
        let _ = self.sources.buffer.set(path.clone());
        let _ = self
            .sources
            .slot(&path)?
            .primary
            .set(Ok(StoredSource::Decoded(Arc::clone(input))));
        let dependency = self.dependency(&path, Some(input), &config, inputs)?;
        let prepared = self.build(&dependency, config, HashSet::from([path.clone()]))?;
        self.report();
        prepared.for_source(&path, &input.text)
    }
}

type CompiledStateSlot = Arc<OnceLock<Result<Arc<CompiledConfig>, String>>>;
type FileReady<'a> = dyn FnMut(&Path, Arc<CompiledConfig>) + 'a;

#[derive(Default)]
struct CompiledStates(Mutex<HashMap<(usize, u64), Vec<CompiledState>>>);

struct CompiledState {
    options: Arc<ProjectSemanticState>,
    imports: Option<FileImports>,
    slot: CompiledStateSlot,
}

impl CompiledStates {
    fn resolve(
        &self,
        base: &Arc<CompiledConfig>,
        options: &Arc<ProjectSemanticState>,
        file: Option<(&FileState, &DeclarationVersions)>,
    ) -> Result<Arc<CompiledConfig>, String> {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let imports = file.map(|(file, _)| &file.imports);
        let key = (&options.syntax, &options.protect, imports);
        let mut hash = DefaultHasher::new();
        key.hash(&mut hash);
        let slot = {
            let mut states = self.0.lock().map_err(|_| "compiled state index poisoned")?;
            let bucket = states
                .entry((Arc::as_ptr(base) as usize, hash.finish()))
                .or_default();
            let hit = bucket
                .iter()
                .find(|state| {
                    key == (
                        &state.options.syntax,
                        &state.options.protect,
                        state.imports.as_ref(),
                    )
                })
                .map(|hit| Arc::clone(&hit.slot));
            let slot = hit.unwrap_or_else(|| {
                let slot = CompiledStateSlot::default();
                bucket.push(CompiledState {
                    options: Arc::clone(options),
                    imports: imports.cloned(),
                    slot: Arc::clone(&slot),
                });
                slot
            });
            drop(states);
            slot
        };
        slot.get_or_init(|| {
            let mut syntax = options.syntax.clone();
            if let Some((file, versions)) = file {
                file.imports
                    .apply_imports(&mut syntax, &base.config.syntax, versions);
            }
            if syntax == base.config.syntax && options.protect == base.config.protect {
                return Ok(Arc::clone(base));
            }
            base.with_project_syntax(syntax, options.protect.clone())
                .map(Arc::new)
                .map_err(|error| error.to_string())
        })
        .clone()
    }
}

pub struct PreparedProject {
    base: Arc<CompiledConfig>,
    graph: Option<Arc<PreparedGraph>>,
    chapter_fingerprint: Option<blake3::Hash>,
    compiled_states: CompiledStates,
    trace: bool,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PreparedGraph {
    root: PathBuf,
    figures: HashSet<PathBuf>,
    input_labels: HashMap<PathBuf, Option<String>>,
    source: SourceTape,
    #[serde(with = "declared::files")]
    files: HashMap<PathBuf, FileState>,
    versions: DeclarationVersions,
    preamble_end: Option<usize>,
    #[serde(skip)]
    fingerprint: Option<blake3::Hash>,
    #[serde(skip)]
    cache_status: &'static str,
}

enum RootResult {
    Complete(Arc<PreparedGraph>),
    Chapter(PreparedSource, Option<String>),
}

#[derive(Clone, Default)]
struct ProjectContext {
    project: ProjectConfig,
    sources: Arc<Sources>,
    /// Canonical identities are stable for this invocation's source snapshot.
    /// Relative requests retain their working directory in the cache key.
    normalized_paths: HashMap<(PathBuf, PathBuf), PathBuf>,
    /// Dependency probes share this invocation's immutable source snapshot.
    /// Missing candidates are rechecked by the next `ProjectContext`.
    input_paths: Arc<Mutex<HashMap<PathBuf, Option<PathBuf>>>>,
}

#[derive(Clone)]
pub struct PreparedSource {
    pub config: Arc<CompiledConfig>,
    pub input_graph: Option<blake3::Hash>,
}

/// A literal `XeTeX` assignment directly preceding a loader selects the codec
/// of the child. Blank lines and TeX comments can separate the two commands.
fn preceding_xetex_encoding(prefix: &str) -> Option<&str> {
    let line = prefix.lines().rev().find_map(|line| {
        let line = line.split('%').next()?.trim();
        (!line.is_empty()).then_some(line)
    })?;
    let value = line.strip_prefix(r"\XeTeXdefaultencoding")?.trim();
    let label = value.strip_prefix('"')?.strip_suffix('"')?;
    (!label.is_empty()
        && label
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c)))
    .then_some(label)
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct SourceTape {
    full: String,
    compacted: Vec<Compaction>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Compaction {
    source: Range<usize>,
    inference_end: usize,
}

impl std::ops::Deref for SourceTape {
    type Target = str;

    fn deref(&self) -> &str {
        &self.full
    }
}

impl SourceTape {
    const fn has_compactions(&self) -> bool {
        !self.compacted.is_empty()
    }

    fn append(&mut self, source: &str) {
        self.full.push_str(source);
    }

    fn append_compacted(&mut self, source: &str) {
        let start = self.full.len();
        let inference_end = self.inference_len() + 1;
        self.full.push_str(source);
        self.compacted.push(Compaction {
            source: start..self.full.len(),
            inference_end,
        });
    }

    fn inference_boundary(&self, end: usize) -> usize {
        let count = self
            .compacted
            .partition_point(|entry| entry.source.end <= end);
        self.compacted[..count]
            .last()
            .map_or(end, |entry| entry.inference_end + (end - entry.source.end))
    }

    fn inference_len(&self) -> usize {
        self.compacted.last().map_or(self.full.len(), |entry| {
            entry.inference_end + (self.full.len() - entry.source.end)
        })
    }

    fn inference_chunks(&self, mut start: usize, end: usize, mut visit: impl FnMut(&str)) {
        let index = self
            .compacted
            .partition_point(|entry| entry.source.end <= start);
        for entry in self.compacted[index..]
            .iter()
            .take_while(|entry| entry.source.end <= end)
        {
            visit(&self.full[start..entry.source.start]);
            visit("\n");
            start = entry.source.end;
        }
        visit(&self.full[start..end]);
    }

    fn inference_prefix(&self, end: usize) -> Cow<'_, str> {
        let length = self.inference_boundary(end);
        if length == end {
            return Cow::Borrowed(&self.full[..end]);
        }
        let mut text = String::with_capacity(length);
        self.inference_chunks(0, end, |chunk| text.push_str(chunk));
        Cow::Owned(text)
    }
}

#[derive(Default)]
struct InferenceBuffer {
    source_end: usize,
    text: String,
}

impl InferenceBuffer {
    fn prefix<'a>(&'a mut self, tape: &'a SourceTape, end: usize) -> &'a str {
        if !tape.has_compactions() {
            return &tape[..end];
        }
        tape.inference_chunks(self.source_end, end, |chunk| self.text.push_str(chunk));
        self.source_end = end;
        &self.text
    }

    fn restore(&mut self, source_end: usize, inferred_end: usize) {
        if source_end < self.source_end {
            self.source_end = source_end;
            self.text.truncate(inferred_end);
        }
    }
}

#[derive(Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "Lazy child reads, image mode, member collection, and boundary reuse track independent graph state."
)]
struct InputGraph {
    has_short_verbs: bool,
    // An executed inputenc load survives return from the included file.
    inputenc: Option<&'static str>,
    lazy_children: bool,
    figures: HashSet<PathBuf>,
    image_mode: bool,
    input_labels: HashMap<PathBuf, Option<String>>,
    decoded_hashes: BTreeMap<PathBuf, Option<[u8; 32]>>,
    all_members: bool,
    selected: HashSet<PathBuf>,
    trace: Option<Box<ProjectTrace>>,
    cache_root: Option<PathBuf>,
    cache_base: Option<Arc<CompiledConfig>>,
    cache: Option<ProjectCache>,
    cache_complete_graph: bool,
    checkpoint_exports: Option<(blake3::Hash, Arc<DeclarationSnapshot>)>,
    full_hash: PrefixHash,
    inference_hash: PrefixHash,
    index_history: blake3::Hasher,
    deferred_scans: Vec<usize>,
    source: SourceTape,
    inference: InferenceBuffer,
    declaration_index: syntax::DeclarationIndex,
    alias_index: crate::source_model::ProjectAliasIndex,
    protection_run: Option<Arc<ProtectionRun>>,
    forecast: Option<Arc<OnceLock<Option<Arc<ProtectionRun>>>>>,
    export_index: crate::source_model::ProjectExportIndex,
    exact_exports: Option<(usize, Arc<DeclarationSnapshot>)>,
    versions: DeclarationVersions,
    version_snapshot: Arc<DeclarationSnapshot>,
    inferred_exports: Option<(usize, Arc<DeclarationSnapshot>)>,
    // Literal binding targets, including definitions with unknown signatures.
    // Their calls may invalidate later dynamic names and must stay in history.
    binding_targets: HashSet<String>,
    literal_inputs_index: Option<LiteralInputState>,
    dynamic_protection: dynamic_inputs::DynamicInputProtection,
    declarations: Option<Arc<DeclarationSnapshot>>,
    pending_snapshot: Option<(usize, Arc<DeclarationSnapshot>)>,
    export_boundary_end: usize,

    files: HashMap<PathBuf, FileState>,
    preamble_end: Option<usize>,
    revision: u64,
    last_options: Option<DeclarationMemo>,
    // This graph belongs to one immutable explicit base configuration. A
    // historical policy refusal can retain the conservative false answer;
    // incomplete source must keep checking when later inputs complete it.
    boundary_policy_refused: bool,
    metrics: Option<ProjectMetrics>,
}

struct ProjectSemanticState {
    syntax: SyntaxConfig,
    protect: ProtectConfig,
}

impl From<Config> for ProjectSemanticState {
    fn from(options: Config) -> Self {
        Self {
            syntax: options.syntax,
            protect: options.protect,
        }
    }
}

struct FileState {
    end: usize,
    options: Option<Arc<ProjectSemanticState>>,
    imports: FileImports,
}

#[derive(Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
struct FileImports {
    document_end: Option<ProjectDocumentEnd>,
    short_verbs: Option<Vec<char>>,
    entry: usize,
    loaders: Vec<LoaderChange>,
}

#[derive(Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
struct LoaderChange {
    at: usize,
    loader: Option<(String, usize)>,
    before: usize,
    after: usize,
}

impl FileImports {
    fn apply_imports(
        &self,
        syntax: &mut SyntaxConfig,
        base: &SyntaxConfig,
        versions: &DeclarationVersions,
    ) {
        syntax.project_document_end = self.document_end;
        if let Some(active) = &self.short_verbs {
            syntax.entry_short_verbs.clone_from(active);
        }
        syntax.commands.clone_from(&base.commands);
        syntax.inferred_environment_aliases.clear();
        syntax.environment_alias_events.clear();
        syntax.environment_argument_events.clear();
        syntax.verbatim_environment_events.clear();
        syntax
            .package_load_events
            .clone_from(&base.package_load_events);
        syntax.command_import_events.clear();
        syntax.column_import_events.clear();
        let updates = self.loaders.iter().map(|change| {
            (
                change.at,
                change.loader.clone(),
                versions.changes(change.before, change.after),
            )
        });
        for (at, loader, delta) in
            std::iter::once((0, None, versions.changes(0, self.entry))).chain(updates)
        {
            if !delta.5.is_empty() {
                syntax
                    .column_import_events
                    .push(crate::config::ColumnImportEvent {
                        at,
                        loader: loader.clone(),
                        columns: delta.5,
                    });
            }
            if !delta.4.is_empty() {
                syntax
                    .verbatim_environment_events
                    .push(crate::config::VerbatimEnvironmentEvent {
                        at,
                        loader: loader.clone(),
                        environments: delta.4,
                    });
            }
            syntax
                .environment_alias_events
                .push(crate::config::EnvironmentAliasEvent {
                    at,
                    loader: loader.clone(),
                    aliases: delta.0,
                });
            syntax
                .environment_argument_events
                .push(crate::config::EnvironmentArgumentEvent {
                    at,
                    loader: loader.clone(),
                    arguments: delta.1,
                });
            syntax
                .package_load_events
                .push(crate::config::PackageLoadEvent {
                    at,
                    loader: loader.clone(),
                    packages: delta.2,
                });
            syntax
                .command_import_events
                .push(crate::config::CommandImportEvent {
                    at,
                    loader,
                    commands: delta.3,
                });
        }
    }
}

#[derive(Default)]
struct PrefixHash {
    end: usize,
    hash: blake3::Hasher,
}

impl PrefixHash {
    fn of(&mut self, source: &str) -> blake3::Hash {
        self.hash.update(&source.as_bytes()[self.end..]);
        self.end = source.len();
        self.hash.finalize()
    }

    fn of_inference(&mut self, source: &SourceTape) -> blake3::Hash {
        source.inference_chunks(self.end, source.len(), |chunk| {
            self.hash.update(chunk.as_bytes());
        });
        self.end = source.len();
        self.hash.finalize()
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct InferredSyntax {
    syntax: SyntaxConfig,
    protect: ProtectConfig,
    aliases: std::collections::BTreeMap<String, crate::config::EnvironmentAlias>,
    arguments: std::collections::BTreeMap<String, crate::config::EnvironmentArguments>,
}

impl InferredSyntax {
    fn from_config(options: &Config) -> Self {
        Self::from_domains(&options.syntax, &options.protect)
    }

    fn from_domains(syntax: &SyntaxConfig, protect: &ProtectConfig) -> Self {
        let mut syntax = syntax.clone();
        Self {
            aliases: std::mem::take(&mut syntax.inferred_environment_aliases),
            arguments: std::mem::take(&mut syntax.inferred_environment_arguments),
            syntax,
            protect: protect.clone(),
        }
    }

    fn into_semantics(mut self) -> ProjectSemanticState {
        self.syntax.inferred_environment_aliases = self.aliases;
        self.syntax.inferred_environment_arguments = self.arguments;
        ProjectSemanticState {
            syntax: self.syntax,
            protect: self.protect,
        }
    }

    fn apply(self, base: &Config) -> Config {
        let state = self.into_semantics();
        base.with_semantics(state.syntax, state.protect)
    }
}

struct DeclarationMemo {
    revision: u64,
    options: Arc<Config>,
    semantic: OnceLock<Arc<ProjectSemanticState>>,
    safe: bool,
    independent_append_safe: bool,
    reader_settled: bool,
    compiled: Option<Arc<syntax::CompiledSyntax>>,
}

struct PreparedPrefix {
    options: Arc<Config>,
    reusable: bool,
    preview: Option<syntax::DeclarationIndex>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeclarationBoundary {
    Current,
    BeforeSeparator,
    RootEnd,
}

impl DeclarationBoundary {
    const fn checkpoint_kind(self, policy_refused: bool) -> u8 {
        match (self, policy_refused) {
            (Self::RootEnd, false) => 4,
            (Self::RootEnd, true) => 5,
            (_, false) => 1,
            (_, true) => 2,
        }
    }
}

struct LiteralInputState {
    end: usize,
    options: Arc<Config>,
    index: crate::literal_expansion::LiteralExpansionIndex,
}

impl DeclarationMemo {
    fn neutral(&self, source: &str) -> bool {
        (self.safe || self.independent_append_safe || self.reader_settled)
            && self.compiled.as_ref().is_some_and(|compiled| {
                syntax::declaration_neutral_segment_with_syntax(source, &self.options, compiled)
            })
    }

    fn whitespace(&self, source: &str, follows_newline: bool) -> bool {
        // With the standard grammar, whitespace after a newline adds no
        // operand, declaration or scope token. The prefix can remain unsafe
        // for subsequent content while retaining its current inferred options.
        follows_newline
            && source.bytes().all(|byte| byte.is_ascii_whitespace())
            && self.compiled.as_ref().is_some_and(|compiled| {
                syntax::declaration_neutral_segment_with_syntax(source, &self.options, compiled)
            })
    }
}

struct Input {
    name: String,
    span: Range<usize>,
}

impl Input {
    fn loader_command<'a>(&self, source: &'a str, syntax: &SyntaxConfig) -> Option<&'a str> {
        let (command, _) = syntax::command_at(source, self.span.start)?;
        (!syntax.commands.contains_key(command) && !ignored_resource_input(self, command, syntax))
            .then_some(command)
    }

    fn plain_file(&self, source: &str, command: &str) -> bool {
        if !matches!(command, "input" | "include")
            || !self
                .name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_./".contains(&byte))
        {
            return false;
        }
        let operand = source[self.span.start + 1 + command.len()..self.span.end].trim_start();
        operand
            .strip_prefix('{')
            .and_then(|value| value.strip_suffix('}'))
            == Some(&self.name)
            || command == "input" && operand == self.name
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DocumentClass {
    Standalone,
    Other,
}

struct ParsedInputs {
    document_class: Option<DocumentClass>,
    inputs: Vec<Input>,
    document_start: Option<usize>,
    protected_end: usize,
}

struct PendingLoader {
    children: std::vec::IntoIter<PathBuf>,
    before: Option<(usize, std::sync::Weak<DeclarationSnapshot>)>,
    options: Arc<Config>,
}

struct InputFrame {
    document_end: Option<ProjectDocumentEnd>,
    document_end_checked: usize,
    document_end_candidate_cursor: usize,
    document_end_index: Option<Arc<crate::layout::DocumentEndIndex>>,
    document_end_pending: Vec<usize>,
    short_verbs: Option<Vec<char>>,
    path: PathBuf,
    file: Arc<ImportSource>,
    capture: bool,
    cursor: usize,
    next: usize,
    loaders: LoaderRun,
    pending: Option<PendingLoader>,
    entry: usize,
    imports: Vec<LoaderChange>,
    before_separator: bool,
    file_endinput: Option<usize>,
}

#[derive(Default)]
struct LoaderRun {
    options: Option<Arc<Config>>,
    end: usize,
    verified: bool,
    document_start: Option<usize>,
    ahead: bool,
}

impl LoaderRun {
    const fn supports_batch(options: &Config) -> bool {
        options.syntax.special.is_empty()
            && options.syntax.command_pattern.is_none()
            && options.syntax.environment_pattern.is_none()
            && options.syntax.condition_pattern.is_none()
            && options.syntax.item_pattern.is_none()
            && options.syntax.argument_between.is_none()
    }

    fn verify(candidates: &[Input], parsed: &ParsedInputs) -> Option<LoaderPosition> {
        (parsed.protected_end <= candidates.first()?.span.start
            && parsed
                .inputs
                .iter()
                .rev()
                .take(candidates.len())
                .map(|item| &item.span)
                .eq(candidates.iter().rev().map(|item| &item.span)))
        .then_some(LoaderPosition {
            document_start: parsed.document_start,
        })
    }

    fn same_options(&self, options: &Arc<Config>) -> bool {
        self.options
            .as_ref()
            .is_some_and(|prior| Arc::ptr_eq(prior, options))
    }

    fn snapshot_before_next(
        &mut self,
        file: &ImportSource,
        next: usize,
        graph: &mut InputGraph,
        config: &Config,
    ) -> Arc<DeclarationSnapshot> {
        let Some(memo) = &graph.last_options else {
            return graph.declaration_snapshot(config);
        };
        if next >= self.end
            || memo.revision != graph.revision
            || self.same_options(&memo.options)
            || graph.declarations.is_some()
            || graph
                .pending_snapshot
                .as_ref()
                .is_some_and(|(end, _)| *end == graph.source.len())
            || !Self::supports_batch(&memo.options)
            || rayon::current_thread_index().is_none()
            || rayon::current_num_threads() < 2
        {
            return graph.declaration_snapshot(config);
        }
        let Some(compiled) = memo.compiled.clone() else {
            return graph.declaration_snapshot(config);
        };
        let options = Arc::clone(&memo.options);
        let candidates = &file.candidates[next..self.end];
        let prefix = &file.text[..file.candidates[self.end - 1].span.end];
        let (snapshot, verified) = rayon::join(
            || graph.declaration_snapshot(config),
            || {
                Self::verify(
                    candidates,
                    &literal_inputs_with_syntax(prefix, &options, &compiled).ok()?,
                )
            },
        );
        if let Some(LoaderPosition { document_start }) = verified {
            self.options = Some(options);
            self.document_start = document_start;
            self.verified = true;
            self.ahead = true;
        }
        snapshot
    }

    #[expect(
        clippy::option_option,
        reason = "A missing loader differs from a located loader with no document start offset."
    )]
    fn locate(
        &mut self,
        graph: &mut InputGraph,
        file: &ImportSource,
        index: usize,
        options: &Arc<Config>,
    ) -> Option<Option<usize>> {
        let input = &file.candidates[index];
        let source = file.text.as_str();
        let cached = index < self.end && self.same_options(options);
        if !cached {
            self.ahead = false;
            let mut end = index;
            let mut cursor = input.span.start;
            for candidate in &file.candidates[index..] {
                if candidate.span.start < cursor
                    || !source[cursor..candidate.span.start]
                        .split_inclusive('\n')
                        .all(|line| {
                            let (text, finished) = line
                                .strip_suffix('\n')
                                .map_or((line, false), |text| (text, true));
                            let text = text.trim_start_matches(|ch: char| ch.is_ascii_whitespace());
                            text.is_empty()
                                || finished && text.starts_with('%') && !text.contains("tift:")
                        })
                    || !candidate
                        .plain_file(source, syntax::command_at(source, candidate.span.start)?.0)
                {
                    break;
                }
                cursor = candidate.span.end;
                end += 1;
            }
            self.end = end;
            self.options = Some(Arc::clone(options));
            self.verified = false;
            if end > index + 1
                && Self::supports_batch(options)
                && let Ok(parsed) = graph.literal_inputs(&source[..cursor])
                && let Some(LoaderPosition { document_start }) =
                    Self::verify(&file.candidates[index..end], &parsed)
            {
                self.verified = true;
                self.document_start = document_start;
            }
        }
        if self.verified {
            if std::mem::take(&mut self.ahead)
                && let Some(metrics) = &mut graph.metrics
            {
                metrics.loader_ahead_hits += 1;
            }
            return Some(self.document_start);
        }
        let parsed = graph.literal_inputs(&source[..input.span.end]).ok()?;
        parsed
            .inputs
            .iter()
            .any(|candidate| candidate.span == input.span)
            .then_some(parsed.document_start)
    }
}

pub struct ProjectInputs {
    root: Option<String>,
}

impl ProjectInputs {
    /// Scan immutable source independently of the shared dependency graph.
    pub(super) fn scan(
        path: &Path,
        source: &str,
        config: &CompiledConfig,
    ) -> Result<Option<Self>, String> {
        if config.config.replacement_only
            || matches!(
                FileKind::from_path(path),
                Some(
                    FileKind::Bibtex
                        | FileKind::Bst
                        | FileKind::Ist
                        | FileKind::Dtx
                        | FileKind::Ins
                )
            )
        {
            return Ok(None);
        }
        let root =
            root_marker(source, config).map_err(|error| format!("{}: {error}", path.display()))?;
        Ok(Some(Self { root }))
    }
}

type DeclarationSnapshot = crate::source_model::ProjectExports;
mod declaration_versions;
use declaration_versions::DeclarationVersions;

impl InputGraph {
    fn observe_inputenc(&mut self, preamble: &str) {
        if let Some(label) = super::source_encoding::inputenc_at_loader(preamble) {
            self.inputenc = Some(label);
        }
    }

    fn take_forecast(&mut self) {
        if let Some(plan) = self.forecast.as_ref().and_then(|forecast| forecast.get()) {
            if let Some(run) = plan {
                self.protection_run = Some(Arc::clone(run));
            }
            self.forecast = None;
        }
    }
    fn checkpoint(&mut self, kind: u8, suffix: &str, config: &Config) -> Option<String> {
        if self.source.len() < LARGE_PROJECT_PREFIX {
            return None;
        }
        if let Some(root) = self.cache_root.take() {
            let base = self.cache_base.take();
            self.cache = ProjectCache::open(&root, base.as_ref().map_or(config, |c| &c.config));
        }
        let cache = self.cache.as_mut()?;
        let full = self.full_hash.of(&self.source);
        if kind == 0 {
            return Some(self.checkpoint_exports.as_ref().map_or_else(
                || cache.key(kind, &[full]),
                |(parent, _)| cache.key(kind, &[*parent, full]),
            ));
        }
        let inferred = if self.source.has_compactions() {
            self.inference_hash.of_inference(&self.source)
        } else {
            full
        };
        Some(cache.key(
            kind,
            &[
                full,
                inferred,
                self.index_history.finalize(),
                blake3::hash(suffix.as_bytes()),
            ],
        ))
    }

    fn restore_index(&mut self, config: &Config) {
        for end in std::mem::take(&mut self.deferred_scans) {
            let started = self.metrics.as_ref().map(|_| Instant::now());
            let _ = syntax::infer_declaration_config_indexed(
                &self.inference.prefix(&self.source, self.source.len())[..end],
                config,
                &mut self.declaration_index,
            );
            let work = self.declaration_index.scan_work();
            let protection_bytes = self.declaration_index.protection_scan_bytes();
            self.record_declaration_work(
                end,
                started.map(|start| start.elapsed()),
                protection_bytes,
                work,
            );
        }
    }

    fn declaration_snapshot(&mut self, config: &Config) -> Arc<DeclarationSnapshot> {
        self.declaration_snapshot_with_preview(config, None)
    }

    fn current_declaration_snapshot(&self) -> Option<&Arc<DeclarationSnapshot>> {
        self.declarations.as_ref().or_else(|| {
            self.pending_snapshot
                .as_ref()
                .filter(|(end, _)| *end == self.source.len())
                .map(|(_, snapshot)| snapshot)
        })
    }

    fn declaration_snapshot_with_preview(
        &mut self,
        config: &Config,
        preview: Option<&syntax::DeclarationIndex>,
    ) -> Arc<DeclarationSnapshot> {
        if let Some(snapshot) = self.current_declaration_snapshot() {
            return Arc::clone(snapshot);
        }
        let key = if self.cache_complete_graph {
            None
        } else {
            self.checkpoint(0, "", config)
        };
        let (snapshot, boundary) = if let Some(cached) = key
            .as_ref()
            .and_then(|key| self.restore_export_checkpoint(key))
        {
            cached
        } else {
            let started = self.metrics.as_ref().map(|_| Instant::now());
            let exports = match self.inferred_exports.take() {
                Some((end, exports)) if end == self.source.len() => exports,
                _ if let Some(exports) = self.protection_run.as_ref().and_then(|run| {
                    run.exports(
                        &self.source,
                        &self.declaration_index,
                        &mut self.export_index,
                    )
                }) =>
                {
                    if let Some(metrics) = &mut self.metrics {
                        metrics.export_ahead_hits += 1;
                    }
                    exports
                }
                _ => {
                    let protection = if self.source.has_compactions() {
                        None
                    } else {
                        preview
                            .unwrap_or(&self.declaration_index)
                            .protected_prefix(&self.source, config)
                    };
                    let run = self.protection_run.as_ref();
                    let borrowed = protection
                        .is_none()
                        .then(|| run?.at(&self.source))
                        .flatten();
                    let ahead = (protection.is_none() && borrowed.is_none())
                        .then(|| run?.shared_at(&self.source))
                        .flatten();
                    let protection = protection
                        .or(borrowed)
                        .or_else(|| ahead.as_ref().map(|ranges| ranges.as_slice()));
                    let exports = self.export_index.snapshot(&self.source, config, protection);
                    if let (Some(metrics), Some(started)) = (&mut self.metrics, started) {
                        metrics.export_calls += 1;
                        metrics.export_ahead_hits +=
                            usize::from(borrowed.is_some() || ahead.is_some());
                        metrics.export_input_bytes += self.source.len();
                        metrics.record_export_index(&self.export_index, self.source.len());
                        if protection.is_none() {
                            metrics.export_protection_input_bytes += self.source.len();
                        }
                        metrics.export_elapsed += started.elapsed();
                        eprintln!(
                            "trace: project-export: end={}, raw-read={}, semantic-start={}, protection={}, \
                                elapsed={:.3} ms",
                            self.source.len(),
                            self.export_index.last_lexed_bytes(),
                            self.export_index.last_semantic_start(),
                            if protection.is_some() {
                                "shared"
                            } else {
                                "full"
                            },
                            started.elapsed().as_secs_f64() * 1000.0
                        );
                    }
                    Arc::new(exports)
                }
            };
            let boundary =
                syntax::project_export_boundary(&self.source[self.export_boundary_end..]);
            if let Some(key) = &key {
                self.save_export_checkpoint(key, &exports, boundary);
            }
            (exports, boundary)
        };
        if let Some(key) = key {
            self.checkpoint_exports = Some((blake3::hash(key.as_bytes()), Arc::clone(&snapshot)));
        }
        self.exact_exports = Some((self.source.len(), Arc::clone(&snapshot)));
        if boundary {
            if self.source.ends_with('\n') {
                self.export_boundary_end = self.source.len();
            }
            self.pending_snapshot = None;
            self.declarations = Some(Arc::clone(&snapshot));
        } else {
            self.pending_snapshot = Some((self.source.len(), Arc::clone(&snapshot)));
        }
        snapshot
    }

    fn restore_export_checkpoint(&mut self, key: &str) -> Option<(Arc<DeclarationSnapshot>, bool)> {
        let (delta, boundary) = self
            .cache
            .as_ref()?
            .get::<(declaration_versions::CheckpointDelta, bool)>(key)?;
        if let Some(metrics) = &mut self.metrics {
            metrics.export_cache_hits += 1;
        }
        let mut previous = self
            .checkpoint_exports
            .take()
            .map(|(_, snapshot)| snapshot)
            .unwrap_or_default();
        delta.apply(Arc::make_mut(&mut previous));
        Some((previous, boundary))
    }

    fn save_export_checkpoint(&mut self, key: &str, exports: &DeclarationSnapshot, boundary: bool) {
        let empty = DeclarationSnapshot::default();
        let previous = self
            .checkpoint_exports
            .as_ref()
            .map_or(&empty, |(_, snapshot)| snapshot);
        if let Some(cache) = &mut self.cache {
            cache.put(
                key.to_owned(),
                &(
                    declaration_versions::CheckpointDelta::between(previous, exports),
                    boundary,
                ),
            );
        }
    }
    fn expand_input_name(
        &mut self,
        expression: &str,
        prefix: &str,
        base: &Config,
        options: &Arc<Config>,
        file: &ImportSource,
        candidate: usize,
    ) -> Option<String> {
        let original_length = self.source.len();
        self.source.full.push_str(prefix);
        let end = self.source.len();
        let previous = self.literal_inputs_index.take();
        let disabled = previous
            .as_ref()
            .is_some_and(|previous| previous.index.expand("", previous.end).is_none());
        let result = (|| {
            let index = if let Some(mut previous) = previous.filter(|previous| {
                previous.end <= end
                    && previous.options.syntax == options.syntax
                    && previous.options.protect == options.protect
            }) {
                let suffix = &self.source[previous.end..];
                let ranges = syntax::protected_ranges(suffix, options).ok();
                if ranges.as_ref().is_some_and(|ranges| {
                    previous
                        .index
                        .append_segment(suffix, base, ranges, previous.end)
                }) {
                    previous.index
                } else {
                    let ranges = self.dynamic_protection.ranges(
                        &self.source,
                        options,
                        file,
                        candidate,
                        disabled,
                    )?;
                    crate::literal_expansion::LiteralExpansionIndex::build(
                        &self.source,
                        base,
                        &ranges,
                    )
                }
            } else {
                let ranges = self.dynamic_protection.ranges(
                    &self.source,
                    options,
                    file,
                    candidate,
                    disabled,
                )?;
                crate::literal_expansion::LiteralExpansionIndex::build(&self.source, base, &ranges)
            };
            let expanded = index.expand(expression, end);
            self.literal_inputs_index = Some(LiteralInputState {
                end,
                options: Arc::clone(options),
                index,
            });
            expanded
        })();
        self.source.full.truncate(original_length);
        result.filter(|name| !name.is_empty() && !name.contains(['\\', '{', '}', '%', '#']))
    }

    fn append(&mut self, source: &str) {
        if let Some(metrics) = &mut self.metrics {
            metrics.append_calls += 1;
            metrics.appended_bytes += source.len();
        }
        self.has_short_verbs |= mentions_short_verbs(source);
        self.record_binding_targets(source);
        self.source.append(source);
        if let Some(run) = &self.protection_run {
            run.advance(self.source.len());
        }
        self.revision = self.revision.wrapping_add(1);
    }

    fn record_declaration_work(
        &mut self,
        input_bytes: usize,
        elapsed: Option<Duration>,
        protection_scan_bytes: usize,
        (scan_bytes, incremental): (usize, bool),
    ) {
        let (Some(metrics), Some(elapsed)) = (&mut self.metrics, elapsed) else {
            return;
        };
        metrics.declaration_calls += 1;
        metrics.declaration_input_bytes += input_bytes;
        metrics.declaration_scan_bytes += scan_bytes;
        metrics.protection_scan_bytes += protection_scan_bytes;
        metrics.declaration_incremental_calls += usize::from(incremental);
        metrics.declaration_full_scans += usize::from(!incremental && scan_bytes > 0);
        metrics.declaration_elapsed += elapsed;
        eprintln!(
            "trace: project-declarations: end={input_bytes}, reader-start={}, \
                protection-bytes={protection_scan_bytes}, elapsed={:.3} ms",
            input_bytes - scan_bytes.min(input_bytes),
            elapsed.as_secs_f64() * 1000.0
        );
    }

    fn append_segment(&mut self, source: &str, neutral: bool) {
        if self.declarations.is_none() {
            self.append(source);
            return;
        }
        let whitespace = source.bytes().all(|byte| byte.is_ascii_whitespace());
        let stable = neutral && (whitespace || self.compaction_preserves_bindings(source));
        if !source.is_empty() && !stable {
            self.declarations = None;
        }
        if stable
            && source.len()
                >= if whitespace {
                    256
                } else {
                    LARGE_PROJECT_PREFIX
                }
        {
            if let Some(metrics) = &mut self.metrics {
                metrics.append_calls += 1;
                metrics.appended_bytes += source.len();
            }
            self.has_short_verbs |= mentions_short_verbs(source);
            self.source.append_compacted(source);
            if let Some(run) = &self.protection_run {
                run.advance(self.source.len());
            }
            self.revision = self.revision.wrapping_add(1);
        } else {
            self.append(source);
        }
    }

    fn record_binding_targets(&mut self, source: &str) {
        for (start, _) in source.match_indices('\\') {
            let Some((name, end)) = syntax::command_at(source, start) else {
                continue;
            };
            let name = name.trim_end_matches('*');
            if !scalar_binding_command(name)
                && !crate::literal_expansion::definition_command(name)
                && !matches!(
                    name,
                    "let"
                        | "futurelet"
                        | "newenvironment"
                        | "renewenvironment"
                        | "NewDocumentEnvironment"
                        | "RenewDocumentEnvironment"
                        | "ProvideDocumentEnvironment"
                        | "DeclareDocumentEnvironment"
                )
            {
                continue;
            }
            let mut target = trivia_end(source, end);
            if source.as_bytes().get(target) == Some(&b'{') {
                target = trivia_end(source, target + 1);
                if name.ends_with("environment") || name.ends_with("Environment") {
                    if let Some(end) = source[target..].find('}') {
                        let name = &source[target..target + end];
                        if !name.is_empty() && !name.contains(['\\', '{', '%']) {
                            self.binding_targets.insert(name.to_owned());
                        }
                    }
                    continue;
                }
            }
            if let Some((target, _)) = syntax::command_at(source, target) {
                self.binding_targets.insert(target.to_owned());
                if name == "newif"
                    && let Some(flag) = target.strip_prefix("if")
                {
                    self.binding_targets.insert(format!("{flag}true"));
                    self.binding_targets.insert(format!("{flag}false"));
                }
            }
        }
    }

    fn compaction_preserves_bindings(&self, source: &str) -> bool {
        let Some(memo) = &self.last_options else {
            return false;
        };
        if source.contains("^^") {
            return false;
        }
        for (start, _) in source.match_indices('\\') {
            let Some((name, end)) = syntax::command_at(source, start) else {
                return false;
            };
            let name = name.trim_end_matches('*');
            if self.binding_targets.contains(name)
                || memo.options.syntax.commands.contains_key(name)
                || memo.options.syntax.environment_aliases.contains_key(name)
                || self
                    .declarations
                    .as_ref()
                    .is_some_and(|state| state.3.contains_key(name))
                || syntax::project_export_reader(name)
                || scalar_binding_command(name)
                || matches!(
                    name,
                    "count"
                        | "dimen"
                        | "skip"
                        | "muskip"
                        | "toks"
                        | "globaldefs"
                        | "advance"
                        | "multiply"
                        | "divide"
                )
                || matches!(
                    name,
                    "expandafter"
                        | "csdef"
                        | "csgdef"
                        | "csedef"
                        | "csxdef"
                        | "cslet"
                        | "undef"
                        | "csundef"
                )
            {
                return false;
            }
            if matches!(name, "begin" | "end") {
                let argument = trivia_end(source, end);
                let Some(finish) = syntax::balanced_end(source, argument, b'{', b'}') else {
                    return false;
                };
                let environment = source[argument + 1..finish - 1].trim();
                if self.binding_targets.contains(environment)
                    || self
                        .declarations
                        .as_ref()
                        .is_some_and(|state| state.1.contains_key(environment))
                    || memo
                        .options
                        .syntax
                        .environment_arguments
                        .contains_key(environment)
                {
                    return false;
                }
            }
        }
        true
    }

    fn append_line(&mut self, source: &str) {
        if source.len() >= 256
            && !self.source.has_compactions()
            && self
                .protection_run
                .as_ref()
                .and_then(|run| run.suffix_state(&self.source, source, true))
                .is_some()
        {
            self.declarations = None;
            self.append(source);
            self.append("\n");
            return;
        }
        let neutral = self
            .last_options
            .as_ref()
            .is_some_and(|memo| memo.revision == self.revision && memo.neutral(source));
        let reusable = neutral
            || self.last_options.as_ref().is_some_and(|memo| {
                memo.revision == self.revision
                    && memo.whitespace(source, self.source.ends_with('\n'))
            });
        if reusable
            && source.is_empty()
            && self.declarations.is_none()
            && let Some((_, exports)) = self.inferred_exports.take_if(|(end, _)| {
                *end == self.source.len()
                    && syntax::project_export_boundary(&self.source[self.export_boundary_end..])
            })
        {
            self.declarations = Some(exports);
            if self.source.ends_with('\n') {
                self.export_boundary_end = self.source.len();
            }
        }
        self.append_segment(source, reusable);
        self.append("\n");
        if reusable {
            self.last_options
                .as_mut()
                .expect("reuse requires memoized options for the current revision")
                .revision = self.revision;
        }
    }

    fn append_prepared_input(&mut self, input: &str, reusable: bool, preserves_exports: bool) {
        self.append(input);
        self.append("\n");
        if !preserves_exports {
            self.declarations = None;
        }
        if reusable {
            self.last_options
                .as_mut()
                .expect("a reusable input prefix carries forward memoized options")
                .revision = self.revision;
        }
    }

    fn infer(&mut self, path: &Path, config: &Config) -> Result<Arc<Config>, String> {
        self.infer_boundary(path, config, DeclarationBoundary::Current)
    }

    fn infer_boundary(
        &mut self,
        path: &Path,
        config: &Config,
        location: DeclarationBoundary,
    ) -> Result<Arc<Config>, String> {
        if let Some(memo) = &self.last_options
            && memo.revision == self.revision
        {
            return Ok(Arc::clone(&memo.options));
        }

        let key_kind = location.checkpoint_kind(self.boundary_policy_refused);
        let key = self.checkpoint(key_kind, "", config);
        if self.cache.is_some() || self.cache_root.is_some() {
            self.index_history
                .update(&(self.source.inference_len() as u64).to_le_bytes());
        }
        let cached: Option<(InferredSyntax, bool, bool, bool, bool)> =
            key.as_ref().and_then(|key| self.cache.as_ref()?.get(key));
        if cached.is_some()
            && let Some(metrics) = &mut self.metrics
        {
            metrics.declaration_cache_hits += 1;
        }
        let (inferred, independent_append_safe, safe, refused, reader_settled) =
            if let Some((options, append, safe, refused, reader)) = cached {
                self.deferred_scans.push(self.source.inference_len());
                (
                    Arc::new(options.apply(config)),
                    append,
                    safe,
                    refused,
                    reader,
                )
            } else {
                let result = self.scan_boundary(config, location);
                let (inferred, independent_append_safe, inferred_boundary) = result
                    .or_else(|error| {
                        if self.source.has_compactions() {
                            syntax::infer_declaration_config_with_reuse(&self.source, config).map(
                                |(options, safe, boundary)| (Arc::new(options), safe, boundary),
                            )
                        } else {
                            Err(error)
                        }
                    })
                    .map_err(|error| {
                        format!("{}: project declarations: {error}", path.display())
                    })?;
                let boundary = if self.boundary_policy_refused {
                    syntax::DeclarationReuseBoundary::PolicyRefused
                } else if !self.source.has_compactions() {
                    inferred_boundary
                } else {
                    syntax::declaration_reuse_boundary_status(&self.source, config)
                };
                let refused = boundary == syntax::DeclarationReuseBoundary::PolicyRefused;
                let safe = boundary == syntax::DeclarationReuseBoundary::Safe;
                let reader = self.declaration_index.reader_settled();
                if let (Some(cache), Some(key)) = (&mut self.cache, key) {
                    cache.put(
                        key,
                        &(
                            InferredSyntax::from_config(&inferred),
                            independent_append_safe,
                            safe,
                            refused,
                            reader,
                        ),
                    );
                }
                (inferred, independent_append_safe, safe, refused, reader)
            };
        self.boundary_policy_refused |= refused;
        let options = self
            .last_options
            .as_ref()
            .filter(|memo| {
                memo.options.syntax == inferred.syntax && memo.options.protect == inferred.protect
            })
            .map_or(inferred, |memo| Arc::clone(&memo.options));
        let compiled = self
            .last_options
            .as_ref()
            .filter(|memo| memo.options.syntax == options.syntax)
            .and_then(|memo| memo.compiled.as_ref().map(Arc::clone))
            .or_else(|| syntax::compile(&options.syntax).ok().map(Arc::new));
        let semantic = self
            .last_options
            .as_mut()
            .filter(|memo| Arc::ptr_eq(&memo.options, &options))
            .map(|memo| std::mem::take(&mut memo.semantic))
            .unwrap_or_default();
        self.last_options = Some(DeclarationMemo {
            revision: self.revision,
            semantic,
            options: Arc::clone(&options),
            safe,
            independent_append_safe,
            reader_settled,
            compiled,
        });
        Ok(options)
    }

    fn scan_boundary(
        &mut self,
        config: &Config,
        location: DeclarationBoundary,
    ) -> Result<(Arc<Config>, bool, syntax::DeclarationReuseBoundary), crate::FormatError> {
        self.restore_index(config);
        let started = self.metrics.as_ref().map(|_| Instant::now());
        let mut reader_elapsed = None;
        let predicted = (!self.source.has_compactions())
            .then(|| {
                self.protection_run.as_ref()?.infer_at(
                    &self.source,
                    &self.declaration_index,
                    &mut self.export_index,
                )
            })
            .flatten();
        if predicted.is_none()
            && !self.source.has_compactions()
            && let Some(ranges) = self
                .protection_run
                .as_ref()
                .and_then(|run| run.shared_at(&self.source))
        {
            self.declaration_index
                .supply_protection(&self.source, config, ranges);
        } else if predicted.is_none()
            && !self.source.has_compactions()
            && let Some(ranges) = self.export_index.settled_protection(&self.source, config)
        {
            // The export snapshot already scanned these exact bytes
            // under the same protection settings.
            #[cfg(debug_assertions)]
            assert_eq!(
                syntax::declaration_export_protection(&self.source, config, None).ok(),
                Some(ranges.as_ref().clone()),
                "export protection differs from a declaration scan at byte {}",
                self.source.len()
            );
            self.declaration_index
                .supply_protection(&self.source, config, ranges);
        }
        let result = if let Some(state) = predicted {
            self.declaration_index = state.reader.clone();
            if let Some(exports) = &state.exports {
                self.inferred_exports = Some((self.source.len(), exports.clone()));
            }
            Ok((
                state.options(config, location != DeclarationBoundary::RootEnd),
                state.independent,
                state.boundary,
            ))
        } else if location == DeclarationBoundary::RootEnd {
            self.declaration_index
                .infer_without_exported_aliases(
                    self.inference.prefix(&self.source, self.source.len()),
                    config,
                )
                .map(|(options, safe, boundary)| (Arc::new(options), safe, boundary))
        } else if (self.source.has_compactions() || self.protection_run.is_none())
            && location == DeclarationBoundary::BeforeSeparator
            && self.declarations.is_none()
            && self.source.len() >= LARGE_PROJECT_PREFIX
            && rayon::current_thread_index().is_some()
            && rayon::current_num_threads() > 1
            && !self
                .cache
                .as_ref()
                .is_some_and(ProjectCache::has_saved_entries)
        {
            self.scan_with_parallel_exports(config, started, &mut reader_elapsed)
                .map(|(options, safe, boundary)| (Arc::new(options), safe, boundary))
        } else {
            self.scan_with_current_exports(config)
                .map(|(options, safe, boundary)| (Arc::new(options), safe, boundary))
        };
        let work = self.declaration_index.scan_work();
        let protection_bytes = self.declaration_index.protection_scan_bytes();
        self.record_declaration_work(
            self.source.inference_len(),
            reader_elapsed.or_else(|| started.map(|start| start.elapsed())),
            protection_bytes,
            work,
        );
        result
    }

    fn scan_with_parallel_exports(
        &mut self,
        config: &Config,
        started: Option<Instant>,
        reader_elapsed: &mut Option<Duration>,
    ) -> Result<(Config, bool, syntax::DeclarationReuseBoundary), crate::FormatError> {
        let end = self.source.len();
        self.source.full.push('\n');
        let inferred_source = self.inference.prefix(&self.source, end);
        let (result, (exports, export_elapsed, ahead)) = rayon::join(
            || {
                let result = self.declaration_index.infer_with_alias_index(
                    inferred_source,
                    config,
                    &mut self.alias_index,
                );
                *reader_elapsed = started.map(|start| start.elapsed());
                result
            },
            || {
                let started = self.metrics.as_ref().map(|_| Instant::now());
                let protection = self
                    .protection_run
                    .as_ref()
                    .and_then(|run| run.shared_at(&self.source));
                let exports = self.export_index.snapshot(
                    &self.source,
                    config,
                    protection.as_ref().map(|r| r.as_slice()),
                );
                (
                    exports,
                    started.map(|start| start.elapsed()),
                    protection.is_some(),
                )
            },
        );
        self.inferred_exports = Some((self.source.len(), Arc::new(exports)));
        if let (Some(metrics), Some(elapsed)) = (&mut self.metrics, export_elapsed) {
            metrics.export_calls += 1;
            metrics.export_input_bytes += self.source.len();
            metrics.export_ahead_hits += usize::from(ahead);
            metrics.export_protection_input_bytes += usize::from(!ahead) * self.source.len();
            metrics.record_export_index(&self.export_index, self.source.len());
            metrics.export_elapsed += elapsed;
        }
        self.source.full.truncate(end);
        result
    }

    fn scan_with_current_exports(
        &mut self,
        config: &Config,
    ) -> Result<(Config, bool, syntax::DeclarationReuseBoundary), crate::FormatError> {
        if !self.source.has_compactions()
            && let Some((end, exports)) = &self.exact_exports
            && *end == self.source.len()
        {
            if self.trace.is_some() {
                eprintln!("trace: project-export-reuse: end={end}");
            }
            self.declaration_index
                .infer_with_known_exports(&self.source, config, exports)
        } else if !self.source.has_compactions() {
            let mut exports = None;
            let result = self.declaration_index.infer_with_export_index(
                &self.source,
                config,
                &mut self.export_index,
                &mut exports,
            );
            if let Some(exports) = exports {
                self.inferred_exports = Some((self.source.len(), Arc::new(exports)));
                if let Some(metrics) = &mut self.metrics {
                    metrics.record_export_index(&self.export_index, self.source.len());
                }
            }
            result
        } else {
            self.declaration_index.infer_with_alias_index(
                self.inference.prefix(&self.source, self.source.len()),
                config,
                &mut self.alias_index,
            )
        }
    }

    fn prepare_prefix(
        &mut self,
        suffix: &str,
        path: &Path,
        config: &Config,
        dynamic: bool,
    ) -> Result<PreparedPrefix, String> {
        if let Some(metrics) = &mut self.metrics {
            metrics.prefix_calls += 1;
        }
        if suffix.len() >= 256
            && !self.source.has_compactions()
            && let Some(state) = self
                .protection_run
                .as_ref()
                .and_then(|run| run.suffix_state(&self.source, suffix, false))
        {
            return Ok(PreparedPrefix {
                options: state.options(config, dynamic),
                reusable: false,
                preview: None,
            });
        }
        if let Some(memo) = &self.last_options
            && memo.revision == self.revision
        {
            let neutral = memo.neutral(suffix);
            if suffix.is_empty() || neutral || memo.whitespace(suffix, self.source.ends_with('\n'))
            {
                return Ok(PreparedPrefix {
                    options: Arc::clone(&memo.options),
                    reusable: neutral,
                    preview: None,
                });
            }
        }
        self.preview_prefix(suffix, path, config, dynamic)
    }

    fn preview_prefix(
        &mut self,
        suffix: &str,
        path: &Path,
        config: &Config,
        dynamic: bool,
    ) -> Result<PreparedPrefix, String> {
        let preview_started = self.metrics.as_ref().map(|_| Instant::now());
        if let Some(metrics) = &mut self.metrics {
            metrics.prefix_preview_calls += 1;
            metrics.prefix_input_bytes += suffix.len();
        }
        // Preview the next input's prefix without copying the cumulative graph.
        // The memo is untouched, and truncation restores its immutable revision.
        let key = self.checkpoint(if dynamic { 3 } else { 6 }, suffix, config);
        if let Some(options) = key
            .as_ref()
            .and_then(|key| self.cache.as_ref()?.get::<InferredSyntax>(key))
        {
            if let (Some(started), Some(metrics)) = (preview_started, &mut self.metrics) {
                metrics.prefix_elapsed += started.elapsed();
            }
            return Ok(PreparedPrefix {
                options: Arc::new(options.apply(config)),
                reusable: false,
                preview: None,
            });
        }
        self.restore_index(config);
        let full_length = self.source.len();
        let inferred_length = self.source.inference_len();
        self.source.full.push_str(suffix);

        let mut preview_index = self.declaration_index.clone();
        let predicted = (!self.source.has_compactions())
            .then(|| self.protection_run.as_ref()?.inference(&self.source))
            .flatten();
        if predicted.is_none()
            && !self.source.has_compactions()
            && let Some(ranges) = self
                .protection_run
                .as_ref()
                .and_then(|run| run.shared_at(&self.source))
        {
            preview_index.supply_protection(&self.source, config, ranges);
        }
        let inferred = if let Some(state) = predicted {
            preview_index = state.reader.clone();
            Ok(state.options(config, dynamic))
        } else if dynamic {
            syntax::infer_declaration_config_indexed(
                self.inference.prefix(&self.source, self.source.len()),
                config,
                &mut preview_index,
            )
            .map(|(options, _, _)| Arc::new(options))
        } else {
            preview_index
                .infer_without_exported_aliases(
                    self.inference.prefix(&self.source, self.source.len()),
                    config,
                )
                .map(|(options, _, _)| Arc::new(options))
        }
        .or_else(|error| {
            if self.source.has_compactions() {
                syntax::infer_declaration_config(&self.source, config).map(Arc::new)
            } else {
                Err(error)
            }
        });

        self.source.full.truncate(full_length);
        self.inference.restore(full_length, inferred_length);
        if let (Some(cache), Some(key), Ok(options)) = (&mut self.cache, key, &inferred) {
            cache.put(key, &InferredSyntax::from_config(options));
        }
        if let (Some(started), Some(metrics)) = (preview_started, &mut self.metrics) {
            metrics.prefix_elapsed += started.elapsed();
        }
        inferred
            .map(|options| PreparedPrefix {
                options,
                reusable: false,
                preview: (!self.source.has_compactions()).then_some(preview_index),
            })
            .map_err(|error| format!("{}: project declarations: {error}", path.display()))
    }

    fn prepare_loader_prefix(
        &mut self,
        suffix: &str,
        path: &Path,
        config: &Config,
        dynamic: bool,
        command: &str,
    ) -> Result<PreparedPrefix, String> {
        if !dynamic
            && suffix.len() >= 64
            && !self.source.has_compactions()
            && let Some(run) = &self.protection_run
        {
            let previous = self.source.len();
            self.source.full.push_str(suffix);
            let result = run.shared_at(&self.source).and_then(|ranges| {
                let mut reader = self.declaration_index.clone();
                reader.supply_protection(&self.source, config, ranges);
                reader.literal_loader_shadowed(&self.source, config, command)
            });
            self.source.full.truncate(previous);
            if result == Some(false) {
                if let Some(metrics) = &mut self.metrics {
                    metrics.prefix_calls += 1;
                }
                return Ok(PreparedPrefix {
                    options: Arc::new(config.clone()),
                    reusable: false,
                    preview: None,
                });
            }
        }
        self.prepare_prefix(suffix, path, config, dynamic)
    }

    fn literal_inputs(&self, source: &str) -> Result<ParsedInputs, String> {
        let memo = self.last_options.as_ref().expect("input options inferred");
        debug_assert_eq!(memo.revision, self.revision);

        memo.compiled.as_ref().map_or_else(
            || literal_inputs(source, &memo.options),
            |compiled| literal_inputs_with_syntax(source, &memo.options, compiled),
        )
    }
}

fn scalar_binding_command(name: &str) -> bool {
    matches!(
        name,
        "newif"
            | "chardef"
            | "mathchardef"
            | "Umathchardef"
            | "countdef"
            | "dimendef"
            | "skipdef"
            | "muskipdef"
            | "toksdef"
            | "attributedef"
            | "integerdef"
            | "newcount"
            | "newdimen"
            | "newskip"
            | "newmuskip"
            | "newtoks"
            | "newbox"
            | "newread"
            | "newwrite"
            | "newfam"
            | "newinsert"
            | "newmarks"
    )
}

impl ProjectContext {
    fn normalized_path(&mut self, path: &Path) -> Result<PathBuf, String> {
        let cwd = if path.is_absolute() {
            PathBuf::new()
        } else {
            std::env::current_dir().map_err(|error| error.to_string())?
        };
        Ok(self.normalized_path_from(path, &cwd))
    }

    fn normalized_path_from(&mut self, path: &Path, cwd: &Path) -> PathBuf {
        let key = (path.to_path_buf(), cwd.to_path_buf());
        if let Some(cached) = self.normalized_paths.get(&key) {
            return cached.clone();
        }
        // Keep parent components until canonicalization so symlink/../file
        // requests preserve their filesystem meaning.
        let requested = if path.is_absolute() {
            path.to_path_buf()
        } else {
            cwd.join(path)
        };

        let resolved = absolute(
            &fs::canonicalize(&requested).unwrap_or_else(|_| requested.clone()),
            cwd,
        );
        self.normalized_paths.insert(key, resolved.clone());
        self.normalized_paths
            .entry((resolved.clone(), PathBuf::new()))
            .or_insert_with(|| resolved.clone());
        resolved
    }

    fn read_normalized_source(&self, path: &Path) -> Result<Arc<String>, String> {
        if let Some(label) = self.project.codec(path, None) {
            return self.sources.read_with_codec(path, label);
        }
        self.sources
            .read(path)
            .map(|source| Arc::clone(&source.text))
    }

    fn has_inputs(
        &mut self,
        path: &Path,
        root: &Path,
        file: &ImportSource,
        config: &CompiledConfig,
    ) -> bool {
        let source = file.text.as_str();
        let mut viable = |input: &Input| {
            let Some(loader) = input.loader_command(source, &config.config.syntax) else {
                return false;
            };
            matches!(loader, "input" | "include")
                || input.name.split(',').any(|name| {
                    self.input_path(name, path, root, false)
                        .ok()
                        .flatten()
                        .is_some()
                })
        };
        file.candidates.iter().any(&mut viable)
            && literal_inputs_with_syntax(source, &config.config, config.compiled_syntax())
                .map_or(true, |parsed| parsed.inputs.iter().any(viable))
    }

    fn resolve_root(
        &mut self,
        path: &Path,
        marker: Option<&str>,
        config: &CompiledConfig,
    ) -> Result<PathBuf, String> {
        let mut current = path.to_path_buf();
        let mut marker = marker.map(str::to_owned);
        let mut visited = HashSet::from([current.clone()]);
        while let Some(name) = marker {
            let parent = current.parent().expect("an absolute file has a parent");
            let candidate = self.normalized_path(&parent.join(name))?;
            if candidate == current {
                break;
            }
            if !visited.insert(candidate.clone()) {
                return Err(format!(
                    "{}: TEX root comment cycle at {}",
                    path.display(),
                    candidate.display()
                ));
            }
            let source = self.read_normalized_source(&candidate).map_err(|error| {
                format!("{}: cannot read explicit TEX root: {error}", path.display())
            })?;
            current = candidate;
            marker = root_marker(&source, config)
                .map_err(|error| format!("{}: {error}", current.display()))?;
        }
        Ok(current)
    }

    fn expand_inputs(
        &mut self,
        root: &Path,
        input_source: Arc<ImportSource>,
        (compiled, config): (&CompiledConfig, &Config),
        graph: &mut InputGraph,
        schedule: Option<&dyn Fn(Arc<ProtectionRun>)>,
        ready: &mut dyn FnMut(&Path, &FileState, &DeclarationVersions) -> bool,
    ) -> Result<(), String> {
        let mut active = HashSet::from([root.to_path_buf()]);
        let mut stack = vec![InputFrame::new(
            root.to_path_buf(),
            input_source,
            false,
            config,
            config,
            graph,
        )];
        while let Some(frame) = stack.last_mut() {
            graph.take_forecast();
            if let (Some(run), Some(schedule)) = (&graph.protection_run, schedule)
                && run.refill_due()
            {
                schedule(Arc::clone(run));
            }
            if let Some(pending) = &mut frame.pending {
                let options = Arc::clone(&pending.options);
                if let Some(child) = pending.children.next() {
                    let last = pending.children.len() == 0;
                    let at = frame.file.candidates[frame.next - 1].span.start;
                    let (input, label) =
                        self.read_child(&child, &frame.file.text[..at], config, graph.inputenc);
                    if graph.all_members {
                        graph
                            .input_labels
                            .entry(child.clone())
                            .or_insert_with(|| label.map(str::to_owned));
                    }
                    let before_separator = frame.capture && last;
                    active.insert(child.clone());
                    stack.push(InputFrame::new(
                        child,
                        input?,
                        before_separator,
                        config,
                        &options,
                        graph,
                    ));
                } else {
                    let before = pending.before.take();
                    frame.pending = None;
                    frame.finish_loader(before, config, graph);
                }
            } else if let Some(pending) =
                self.next_loader(frame, root, (compiled, config), &active, graph, schedule)?
            {
                frame.pending = Some(pending);
            } else {
                if frame.path != root && frame.document_end.is_none() {
                    frame.find_document_end(
                        frame.file_endinput.unwrap_or(frame.file.text.len()),
                        compiled,
                        graph,
                    );
                }
                if matches!(frame.document_end, Some(ProjectDocumentEnd::Child(_))) {
                    for parent in stack.iter_mut().rev().skip(1) {
                        let end = parent.file.candidates[parent.next - 1].span.end;
                        parent.document_end = Some(if parent.path == root {
                            ProjectDocumentEnd::Root(end)
                        } else {
                            ProjectDocumentEnd::Loader(end)
                        });
                        parent.file_endinput = Some(end);
                        if let Some(pending) = &mut parent.pending {
                            pending.children = Vec::new().into_iter();
                        }
                    }
                }
                let frame = stack
                    .pop()
                    .expect("the current frame remains on the stack until finished");
                active.remove(&frame.path);
                let next_sibling = stack
                    .last()
                    .and_then(|parent| parent.pending.as_ref())
                    .is_some_and(|pending| pending.children.len() != 0);
                if frame.finish(root, config, graph, ready, next_sibling)? {
                    if graph.trace.is_some() {
                        for ancestor in stack.iter().rev() {
                            if !graph.files.contains_key(&ancestor.path)
                                && let Some(metrics) = &mut graph.metrics
                            {
                                metrics.files += 1;
                            }
                            graph.trace_exit(&ancestor.path, ancestor.file.text.len());
                        }
                    }
                    break;
                }
            }
        }
        Ok(())
    }
}

impl InputFrame {
    fn new(
        path: PathBuf,
        file: Arc<ImportSource>,
        before_separator: bool,
        config: &Config,
        endinput_config: &Config,
        graph: &mut InputGraph,
    ) -> Self {
        graph.trace_enter();
        if graph.all_members && graph.cache.is_some() {
            let hash = Some(*blake3::hash(file.text.as_bytes()).as_bytes());
            graph
                .decoded_hashes
                .entry(path.clone())
                .and_modify(|seen| {
                    if *seen != hash {
                        *seen = None;
                    }
                })
                .or_insert(hash);
        }
        let capture = (graph.all_members || graph.selected.contains(&path))
            && !graph.files.contains_key(&path);
        let entry = if capture {
            let snapshot = graph.declaration_snapshot(config);
            graph.versions.record(&mut graph.version_snapshot, snapshot)
        } else {
            0
        };
        let endinput_config = graph
            .last_options
            .as_ref()
            .filter(|memo| memo.revision == graph.revision)
            .map_or(endinput_config, |memo| memo.options.as_ref());
        let file_endinput = syntax::file_endinput(&file.text, endinput_config)
            .ok()
            .flatten();
        Self {
            document_end: None,
            document_end_checked: 0,
            document_end_candidate_cursor: 0,
            document_end_index: None,
            document_end_pending: Vec::new(),
            short_verbs: graph
                .has_short_verbs
                .then(|| short_verbs(&graph.source, config))
                .flatten(),
            path,
            file,
            capture,
            cursor: 0,
            next: 0,
            loaders: LoaderRun::default(),
            pending: None,
            entry,
            imports: Vec::new(),
            before_separator,
            file_endinput,
        }
    }
}

fn project_file_segment(source: &str, start: usize, endinput: Option<usize>) -> Cow<'_, str> {
    let Some(endinput) = endinput else {
        return Cow::Borrowed(source);
    };
    let visible = endinput.saturating_sub(start).min(source.len());
    if visible == source.len() {
        return Cow::Borrowed(source);
    }
    let mut projected = String::with_capacity(source.len());
    projected.push_str(&source[..visible]);
    projected.extend(source.as_bytes()[visible..].iter().map(|byte| {
        if matches!(byte, b'\n' | b'\r') {
            *byte as char
        } else {
            ' '
        }
    }));
    Cow::Owned(projected)
}

impl ProjectContext {
    fn read_child<'a>(
        &self,
        child: &Path,
        prefix: &'a str,
        config: &'a Config,
        inputenc: Option<&'static str>,
    ) -> (Result<Arc<ImportSource>, String>, Option<&'a str>) {
        let codec = preceding_xetex_encoding(prefix)
            .or_else(|| config.project.codec(child, None).and(inputenc));
        let mut label = config.project.codec(child, codec);
        let input = self.sources.import(child, label).or_else(|error| {
            if codec.is_none()
                && let Some(inherited) = inputenc
            {
                label = config.project.codec(child, Some(inherited));
                self.sources.import(child, label)
            } else {
                Err(error)
            }
        });
        (input, label)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "A traversal step advances the declaration, input, and source cursors together."
    )]
    fn next_loader(
        &mut self,
        frame: &mut InputFrame,
        root: &Path,
        (compiled, config): (&CompiledConfig, &Config),
        active: &HashSet<PathBuf>,
        graph: &mut InputGraph,
        schedule: Option<&dyn Fn(Arc<ProtectionRun>)>,
    ) -> Result<Option<PendingLoader>, String> {
        let input_source = Arc::clone(&frame.file);
        let source = input_source.text.as_str();
        let cursor = frame.cursor;
        while let Some(input) = input_source.candidates.get(frame.next) {
            if frame
                .file_endinput
                .is_some_and(|endinput| input.span.start >= endinput)
            {
                break;
            }
            if frame.path != root && frame.document_end.is_none() {
                frame.find_document_end(input.span.start, compiled, graph);
                if frame.document_end.is_some() {
                    break;
                }
            }
            let path = frame.path.as_path();
            let index = frame.next;
            frame.next += 1;
            let Some(command) = input.loader_command(source, &config.syntax) else {
                continue;
            };
            // A literal loader without a local target contributes only its
            // original source text. Leave it in the pending suffix instead of
            // creating a declaration checkpoint and scanning the cumulative
            // graph twice. Dynamic filenames still need prefix inference.

            let dynamic = input.name.contains('\\');
            let mode = standalone::setting(source, input, command);
            if command == "includestandalone"
                && standalone::call_mode(source, input).unwrap_or(graph.image_mode)
            {
                continue;
            }
            let literal_paths = if dynamic {
                Vec::new()
            } else {
                let paths = self.loader_paths(&input.name, command, path, root, &config.syntax)?;
                if paths.is_empty() && mode.is_none() {
                    continue;
                }
                paths
            };
            // Read only as far as this candidate. Later text can use raw
            // environments whose definitions have not been imported yet.
            let options = graph.infer(path, config)?;
            let Some(LoaderPosition { document_start }) =
                frame
                    .loaders
                    .locate_with_prediction(graph, &input_source, index, &options)
            else {
                continue;
            };
            let prefix = graph.prepare_loader_prefix(
                &source[cursor..input.span.start],
                path,
                config,
                dynamic,
                command,
            )?;
            if prefix.options.syntax.commands.contains_key(command) {
                continue;
            }
            if let Some(image) = mode {
                graph.image_mode = image;
            }
            if literal_paths.is_empty() && !dynamic {
                continue;
            }
            if command == "includestandalone" {
                graph.figures.extend(literal_paths);
                continue;
            }
            if path == root
                && let Some(schedule) = schedule
            {
                frame.schedule_protection(graph, index, &self.sources, config, schedule);
            }
            let children = if dynamic {
                let name = graph.expand_input_name(
                    &input.name,
                    &source[cursor..input.span.start],
                    config,
                    &prefix.options,
                    &input_source,
                    index,
                );
                self.loader_paths(
                    name.as_deref().unwrap_or(""),
                    command,
                    path,
                    root,
                    &config.syntax,
                )?
            } else {
                literal_paths
            };
            if path == root && graph.preamble_end.is_none() {
                graph.preamble_end =
                    document_start.map(|start| graph.source.len() + start.saturating_sub(cursor));
            }
            if cursor == 0 {
                graph.observe_inputenc(&source[..input.span.start]);
            }
            let before = frame.append_loader(graph, input, config, &prefix, command);
            let children = self.pending_children(children, active, graph.lazy_children);
            return Ok(Some(PendingLoader {
                children: children.into_iter(),
                before,
                options,
            }));
        }
        Ok(None)
    }

    fn pending_children(
        &self,
        children: Vec<PathBuf>,
        active: &HashSet<PathBuf>,
        lazy: bool,
    ) -> Vec<PathBuf> {
        if active.len() >= MAX_INPUT_DEPTH {
            return Vec::new();
        }
        let children: Vec<_> = children
            .into_iter()
            .filter(|child| !active.contains(child))
            .collect();
        // Prefetch independent bytes, but select the decoder only when the child
        // executes: the preceding member of a loader list can load inputenc.
        if !lazy && children.len() > 1 && rayon::current_thread_index().is_some() {
            use rayon::prelude::*;
            children.par_iter().for_each(|child| {
                if let Ok(slot) = self.sources.slot(child) {
                    let _ = slot.load(child, &self.sources);
                }
            });
        }
        children
    }
}

impl LoaderRun {
    fn locate_with_prediction(
        &mut self,
        graph: &mut InputGraph,
        file: &Arc<ImportSource>,
        index: usize,
        options: &Arc<Config>,
    ) -> Option<LoaderPosition> {
        let started = graph.metrics.as_ref().map(|_| Instant::now());
        let located = graph
            .protection_run
            .as_ref()
            .and_then(|run| run.loader(graph.source.len(), file, &file.candidates[index], options));
        let position = match located {
            Some(prediction) => prediction.position?,
            None => LoaderPosition {
                document_start: self.locate(graph, file, index, options)?,
            },
        };
        if let Some(start) = started {
            eprintln!(
                "trace: project-loader: elapsed={:.3} ms",
                start.elapsed().as_secs_f64() * 1000.0
            );
        }
        Some(position)
    }
}

#[derive(Clone, Copy)]
struct LoaderPosition {
    document_start: Option<usize>,
}

impl InputFrame {
    fn schedule_protection(
        &self,
        graph: &mut InputGraph,
        index: usize,
        sources: &Sources,
        config: &Config,
        schedule: &dyn Fn(Arc<ProtectionRun>),
    ) {
        if config.project.encoding.is_none()
            && config.project.encodings.is_empty()
            && self.capture
            && self.loaders.verified
            && self.loaders.end >= index + 3
            && graph.protection_run.is_none()
            && graph.forecast.is_none()
            && graph.source.len() >= LARGE_PROJECT_PREFIX
            && !graph
                .cache
                .as_ref()
                .is_some_and(ProjectCache::has_saved_entries)
            && let Some(run) = ProtectionRun::from_cached_leaves(
                &graph.source,
                &self.file,
                self.cursor,
                &self.file.candidates[index..self.loaders.end],
                &self.path,
                sources,
                config,
            )
        {
            schedule(Arc::clone(&run));
            graph.protection_run = Some(run);
        }
    }

    fn append_loader(
        &self,
        graph: &mut InputGraph,
        input: &Input,
        config: &Config,
        prefix: &PreparedPrefix,
        command: &str,
    ) -> Option<(usize, std::sync::Weak<DeclarationSnapshot>)> {
        let source = self.file.text.as_str();
        let cursor = self.cursor;
        let segment = project_file_segment(
            &source[cursor..input.span.start],
            cursor,
            self.file_endinput,
        );
        graph.append_segment(&segment, prefix.reusable);
        let before = if self.capture {
            Some(graph.declaration_snapshot_with_preview(config, prefix.preview.as_ref()))
        } else {
            None
        };
        graph.append_prepared_input(
            &source[input.span.clone()],
            prefix.reusable,
            prefix.reusable
                && input.plain_file(source, command)
                && (command == "include" || syntax::input_package(&input.name).is_none())
                && before
                    .as_ref()
                    .is_some_and(|snapshot| !snapshot.3.contains_key(command)),
        );
        before.map(|snapshot| {
            let identity = Arc::downgrade(&snapshot);
            (
                graph.versions.record(&mut graph.version_snapshot, snapshot),
                identity,
            )
        })
    }
}

impl InputFrame {
    fn find_document_end(&mut self, limit: usize, config: &CompiledConfig, graph: &mut InputGraph) {
        let started = graph.metrics.as_ref().map(|_| Instant::now());
        let mut work = graph
            .metrics
            .as_ref()
            .map(|_| crate::layout::document_trace::DocumentEndWork::default());
        self.find_document_end_inner(limit, config, graph, work.as_mut());
        if let Some(mut work) = work {
            work.record_call(started.map(|started| started.elapsed()));
            if let Some(metrics) = graph.metrics.as_mut() {
                metrics.record_document_end(&work);
            }
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Candidate discovery and validation share the incremental reader boundary."
    )]
    fn find_document_end_inner(
        &mut self,
        limit: usize,
        config: &CompiledConfig,
        graph: &InputGraph,
        mut work: Option<&mut crate::layout::document_trace::DocumentEndWork>,
    ) {
        let Some(opener) = graph.preamble_end else {
            return;
        };
        let Some(segment) = self.file.text.get(self.cursor..limit) else {
            return;
        };
        let checked = self.document_end_checked.max(self.cursor);
        if checked > limit || segment.get(checked - self.cursor..).is_none() {
            return;
        }
        let candidate_started = work.as_ref().map(|_| Instant::now());
        let mut candidate_scan_bytes = 0;
        if self.document_end_index.is_none() {
            let new_segment = &segment[checked - self.cursor..];
            // Most input files contain ordinary environment terminators. Keep
            // the cheap document-name guard before building the file-wide
            // candidate index; indexing every ordinary end command made the
            // project path slower for files that cannot contain a document end.
            if !self.file.may_contain_document_end || !new_segment.contains(r"\end") {
                // Keep enough overlap for a control word split across two
                // loader slices. Once the introducer is seen, the file index
                // handles any amount of trivia before the environment name.
                self.document_end_checked = limit.saturating_sub(r"\end".len() - 1).max(checked);
                return;
            }
            let (index, built) = self.file.document_end_index();
            if built {
                candidate_scan_bytes = index.scan_bytes();
                debug_assert_eq!(index.candidate_count(), index.candidates().len());
            }
            self.document_end_index = Some(Arc::clone(index));
        }
        let index = Arc::clone(
            self.document_end_index
                .as_ref()
                .expect("document-end index initialized"),
        );
        let candidates = index.candidates();
        let mut ready = Vec::new();
        let mut pending = Vec::new();
        let mut reader_waiting = Vec::new();
        for candidate in self.document_end_pending.drain(..) {
            let (_, end) = candidates[candidate];
            if end <= limit {
                if document_end_reader_end(&self.file.text, end) <= limit {
                    ready.push(candidate);
                } else {
                    reader_waiting.push(candidate);
                }
            } else {
                pending.push(candidate);
            }
        }
        while self.document_end_candidate_cursor < candidates.len()
            && candidates[self.document_end_candidate_cursor].0 < limit
        {
            let candidate = self.document_end_candidate_cursor;
            self.document_end_candidate_cursor += 1;
            let (at, end) = candidates[candidate];
            if at < checked && end <= checked {
                continue;
            }
            if end <= limit {
                if document_end_reader_end(&self.file.text, end) <= limit {
                    ready.push(candidate);
                } else {
                    reader_waiting.push(candidate);
                }
            } else {
                pending.push(candidate);
            }
        }
        // Keep a candidate pending until the complete physical line is part
        // of the executed prefix. A short verb may close after the apparent
        // terminator; lookahead beyond the loader cut cannot establish that
        // the candidate is safe to commit.
        pending.extend(reader_waiting);
        let validation_limit = limit;
        self.document_end_pending = pending;
        self.document_end_checked = limit;
        if let Some(work) = work.as_deref_mut() {
            work.record_candidate_scan(
                candidate_scan_bytes,
                ready.len(),
                candidate_started.map(|started| started.elapsed()),
            );
        }
        if ready.is_empty() {
            return;
        }
        let Some(validation_segment) = self.file.text.get(self.cursor..validation_limit) else {
            return;
        };
        let mut expanded = graph.source.to_string();
        let offset = expanded.len();
        expanded.push_str(validation_segment);
        if ready
            .iter()
            .any(|&candidate| candidates[candidate].0 < checked)
        {
            if let Some(close) = crate::layout::project_document_close_in(
                &expanded,
                opener,
                0,
                offset + limit - self.cursor,
                config,
                work,
            ) && close > offset
            {
                let local_end = self.cursor + close - offset;
                self.document_end = Some(ProjectDocumentEnd::Child(local_end));
                self.file_endinput = Some(local_end);
            }
            return;
        }
        let indexed: Vec<_> = ready
            .iter()
            .map(|&candidate| {
                let (at, end) = candidates[candidate];
                (offset + at - self.cursor, offset + end - self.cursor)
            })
            .collect();
        let start = offset + checked - self.cursor;
        if let Some(close) = crate::layout::project_document_close_in_indexed(
            &expanded,
            opener,
            start,
            &indexed,
            offset + limit - self.cursor,
            config,
            work,
        ) && close > offset
        {
            let local_end = self.cursor + close - offset;
            self.document_end = Some(ProjectDocumentEnd::Child(local_end));
            self.file_endinput = Some(local_end);
        }
    }

    fn finish_loader(
        &mut self,
        before: Option<(usize, std::sync::Weak<DeclarationSnapshot>)>,
        config: &Config,
        graph: &mut InputGraph,
    ) {
        let input = &self.file.candidates[self.next - 1];
        graph.append_line("");
        self.cursor = input.span.end;
        let Some((before, identity)) = before else {
            return;
        };
        if self.capture
            && self.next < self.file.candidates.len()
            && !graph.source.has_compactions()
            && graph.source.len() >= LARGE_PROJECT_PREFIX
            && graph.declarations.is_none()
            && graph.pending_snapshot.is_none()
            && graph
                .last_options
                .as_ref()
                .is_some_and(|memo| memo.revision != graph.revision)
        {
            let _ = graph.infer(&self.path, config);
        }
        let after = self
            .loaders
            .snapshot_before_next(&self.file, self.next, graph, config);
        if !self.capture || identity.ptr_eq(&Arc::downgrade(&after)) {
            return;
        }
        let after = graph.versions.record(&mut graph.version_snapshot, after);
        // Equal exported facts retain their version even when snapshot
        // allocation changed. Do not propagate an empty loader event.
        if before == after {
            return;
        }
        self.imports.push(LoaderChange {
            at: input.span.end,
            loader: self.file.loader_at(input.span.start).cloned(),
            before,
            after,
        });
    }

    fn finish(
        self,
        root: &Path,
        config: &Config,
        graph: &mut InputGraph,
        ready: &mut dyn FnMut(&Path, &FileState, &DeclarationVersions) -> bool,
        next_sibling: bool,
    ) -> Result<bool, String> {
        let path = self.path.as_path();
        let source = self.file.text.as_str();
        let cursor = self.cursor;
        if path == root && graph.preamble_end.is_none() && source.contains("document") {
            graph.infer(path, config)?;
            graph.preamble_end = graph
                .literal_inputs(source)
                .ok()
                .and_then(|parsed| parsed.document_start)
                .map(|start| graph.source.len() + start.saturating_sub(cursor));
        }
        let tail = project_file_segment(&source[cursor..], cursor, self.file_endinput);
        if cursor == 0 {
            graph.observe_inputenc(&tail);
        }
        graph.append_line(&tail);
        let mut stop = false;
        if !graph.files.contains_key(path) {
            // Retain the exact first-inclusion state. Incomplete file tails
            // keep lazy restoration; a later source may complete their reader.
            if self.capture || next_sibling && graph.source.len() < LARGE_PROJECT_PREFIX {
                let location = if path == root {
                    DeclarationBoundary::RootEnd
                } else if self.before_separator {
                    DeclarationBoundary::BeforeSeparator
                } else {
                    DeclarationBoundary::Current
                };
                let _ = graph.infer_boundary(path, config, location);
            }
            // Retain only a memo that already describes this exact first
            // inclusion. Invalidated suffixes keep lazy full inference, so a
            // chapter can still complete declarations from preceding inputs.
            let memo = graph
                .last_options
                .as_ref()
                .filter(|memo| memo.revision == graph.revision);
            let options = memo.map(|memo| {
                Arc::clone(memo.semantic.get_or_init(|| {
                    Arc::new(ProjectSemanticState {
                        syntax: memo.options.syntax.clone(),
                        protect: memo.options.protect.clone(),
                    })
                }))
            });
            let state = FileState {
                end: graph.source.len(),
                options,
                imports: FileImports {
                    document_end: self.document_end,
                    short_verbs: self.short_verbs,
                    entry: self.entry,
                    loaders: self.imports,
                },
            };
            if self.capture && memo.is_some_and(|memo| memo.reader_settled || memo.safe) {
                stop = ready(path, &state, &graph.versions);
            }
            graph.files.insert(path.to_owned(), state);
        }
        graph.trace_exit(path, source.len());
        Ok(stop)
    }
}

impl ProjectContext {
    fn loader_paths(
        &mut self,
        names: &str,
        command: &str,
        input: &Path,
        root: &Path,
        config: &SyntaxConfig,
    ) -> Result<Vec<PathBuf>, String> {
        if command == "standaloneconfig" {
            return Ok(Vec::new());
        }
        if command == "includestandalone" {
            return Ok(self
                .input_path(&format!("{names}.tex"), input, root, false)?
                .into_iter()
                .collect());
        }
        let file = matches!(command, "input" | "include");
        if command == "LoadLetterOption" {
            return Ok(self
                .input_path(names, input, root, false)?
                .into_iter()
                .collect());
        }
        // TeX reads a comma in an existing filename literally. When no such
        // file exists, retain per-member lookup for configured input lists.
        if file
            && names.contains(',')
            && let Some(path) = self.input_path(names, input, root, true)?
        {
            return Ok(if ignored_input_extension(names, config) {
                Vec::new()
            } else {
                vec![path]
            });
        }
        let mut targets = Vec::new();
        for name in names
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            if (!file || !ignored_input_extension(name, config))
                && let Some(path) = self.input_path(name, input, root, file)?
            {
                targets.push(path);
            }
        }
        Ok(targets)
    }

    fn input_path(
        &mut self,
        name: &str,
        input: &Path,
        root: &Path,
        tex_input: bool,
    ) -> Result<Option<PathBuf>, String> {
        // Standard input paths are normally relative to the main document's
        // working directory. A sibling fallback supports nested local settings.
        let root_directory = root.parent();
        let input_directory = input
            .parent()
            .filter(|directory| Some(*directory) != root_directory);
        for directory in [root_directory, input_directory].into_iter().flatten() {
            let candidate = directory.join(name);
            // TeX also tries section.one.tex for \input{section.one}.
            #[expect(
                clippy::case_sensitive_file_extension_comparisons,
                reason = "TeX adds the literal .tex suffix; an explicit .TEX name can coexist on disk."
            )]
            let tex_candidate = (tex_input && !name.ends_with(".tex"))
                .then(|| candidate.with_added_extension("tex"));
            for candidate in tex_candidate.into_iter().chain(std::iter::once(candidate)) {
                // An explicitly supplied in-memory source is already part of
                // this invocation's snapshot, even if a prior probe missed it.
                let result = if self.sources.contains(&candidate)? {
                    self.input_paths
                        .lock()
                        .map_err(|_| "input path index poisoned")?
                        .insert(candidate.clone(), Some(candidate.clone()));
                    Some(candidate)
                } else if let Some(cached) = {
                    self.input_paths
                        .lock()
                        .map_err(|_| "input path index poisoned")?
                        .get(&candidate)
                        .cloned()
                } {
                    if cached.is_some() {
                        cached
                    } else {
                        let path = self
                            .normalized_paths
                            .get(&(candidate.clone(), PathBuf::new()))
                            .cloned()
                            .unwrap_or_else(|| absolute(&candidate, Path::new("")));
                        self.sources.contains(&path)?.then_some(path)
                    }
                } else {
                    let path = self.normalized_path(&candidate)?;
                    let result = (self.sources.contains(&path)? || path.is_file()).then_some(path);
                    self.input_paths
                        .lock()
                        .map_err(|_| "input path index poisoned")?
                        .insert(candidate, result.clone());
                    result
                };
                if result.is_some() {
                    return Ok(result);
                }
            }
        }
        Ok(None)
    }

    fn sibling_lists(
        &self,
        directory: &Path,
        config: Arc<CompiledConfig>,
    ) -> Result<Arc<CompiledConfig>, String> {
        let mut selected_bytes = 0u64;
        let paths: Vec<_> = WalkBuilder::new(directory)
            .hidden(false)
            .follow_links(false)
            .max_depth(Some(1))
            .sort_by_file_path(Ord::cmp)
            .build()
            .filter_map(Result::ok)
            .filter_map(|entry| {
                if !entry.file_type().is_some_and(|kind| kind.is_file())
                    || !matches!(
                        FileKind::from_path(entry.path()),
                        Some(FileKind::Tex | FileKind::Tikz | FileKind::Style | FileKind::Class)
                    )
                {
                    return None;
                }
                let bytes = entry.metadata().ok()?.len();
                if bytes > MAX_SIBLING_LIST_FILE_BYTES
                    || selected_bytes.saturating_add(bytes) > MAX_SIBLING_LIST_BYTES
                {
                    return None;
                }
                selected_bytes += bytes;
                Some(entry.into_path())
            })
            .take(MAX_SIBLING_LIST_FILES)
            .collect();
        let declarations = |path: PathBuf| {
            let text = if let Some(label) = config.config.project.codec(&path, None) {
                self.sources.read_with_codec(&path, label).ok()?
            } else {
                self.sources.read(&path).ok()?.text.clone()
            };
            Some(syntax::ListEnvironmentDependencies::from_source(
                &text, &config,
            ))
        };
        let dependencies: Vec<_> = if rayon::current_thread_index().is_some() && paths.len() > 1 {
            use rayon::iter::{IntoParallelIterator, ParallelIterator};
            paths.into_par_iter().filter_map(declarations).collect()
        } else {
            paths.into_iter().filter_map(declarations).collect()
        };
        let mut known = config.config.syntax.list_environments.clone();
        loop {
            let before = known.len();
            for file in &dependencies {
                known.extend(file.resolve(&known));
            }
            if known.len() == before {
                break;
            }
        }
        if known.len() == config.config.syntax.list_environments.len() {
            return Ok(config);
        }
        let mut syntax = config.config.syntax.clone();
        syntax.list_environments = known;
        config
            .with_project_syntax(syntax, config.config.protect.clone())
            .map(Arc::new)
            .map_err(|error| error.to_string())
    }
}

impl PreparedProject {
    pub(super) fn input_graph(&self) -> Option<blake3::Hash> {
        self.chapter_fingerprint
            .or_else(|| self.graph.as_ref().and_then(|graph| graph.fingerprint))
    }

    /// Expand imports once in TeX execution order, then use the frozen
    /// declarations of each file independently.
    pub(super) fn for_source(&self, path: &Path, source: &str) -> Result<PreparedSource, String> {
        self.for_effective_source(path, source, &self.base)
    }

    pub(super) fn for_effective_source(
        &self,
        path: &Path,
        source: &str,
        base: &Arc<CompiledConfig>,
    ) -> Result<PreparedSource, String> {
        let started = self.trace.then(Instant::now);
        let result = self.prepare_source(path, source, base);
        if let Some(started) = started {
            eprintln!(
                "trace: {}: project-config: elapsed={:.3} ms",
                path.display(),
                started.elapsed().as_secs_f64() * 1000.0
            );
        }
        result
    }

    fn prepare_source(
        &self,
        path: &Path,
        source: &str,
        config: &Arc<CompiledConfig>,
    ) -> Result<PreparedSource, String> {
        let Some(graph) = &self.graph else {
            return Ok(PreparedSource {
                config: Arc::clone(&self.base),
                input_graph: self.chapter_fingerprint,
            });
        };
        let file = graph.files.get(path);
        let options = if let Some(options) = file.and_then(|file| file.options.as_ref()) {
            Arc::clone(options)
        } else if let Some(file) = file {
            let inference = graph.source.inference_prefix(file.end);
            let options = syntax::infer_declaration_config(&inference, &config.config)
                .or_else(|error| {
                    if matches!(inference, Cow::Borrowed(_)) {
                        Err(error)
                    } else {
                        syntax::infer_declaration_config(&graph.source[..file.end], &config.config)
                    }
                })
                .map_err(|error| format!("{}: project declarations: {error}", path.display()))?;
            Arc::new(ProjectSemanticState::from(options))
        } else {
            // A not-yet-included chapter can use the explicit root's
            // preamble without importing unrelated chapters.
            let end = graph.preamble_end.unwrap_or(graph.source.len());
            let mut declarations = graph.source[..end].to_owned();
            declarations.push('\n');
            declarations.push_str(source);

            let mut options = syntax::infer_declaration_config(&declarations, &config.config)
                .map_err(|error| format!("{}: project declarations: {error}", path.display()))?;
            // Chapters outside the traversed include set still inherit readers
            // installed by the root class and its preamble.
            if let Some(active) = short_verbs(&graph.source[..end], &config.config) {
                options.syntax.entry_short_verbs = active;
            }
            if mentions_short_verbs(&graph.source)
                && let Some(at) = wrapper_chapter_call(graph, path, &config.config)
                && let Some(active) = short_verbs(&graph.source[..at], &config.config)
            {
                options.syntax.entry_short_verbs = active;
            }
            Arc::new(ProjectSemanticState::from(options))
        };
        let config = self.compiled_states.resolve(
            config,
            &options,
            file.map(|state| (state, &graph.versions)),
        )?;
        Ok(PreparedSource {
            config,
            input_graph: self.input_graph(),
        })
    }
}

// Resolve a document-level call whose entire replacement is one file loader.
// A filename operand may contain zero-argument macros with literal replacements.
fn wrapper_chapter_call(graph: &PreparedGraph, path: &Path, config: &Config) -> Option<usize> {
    let source = &*graph.source;
    let body = graph.preamble_end?;
    let config = macro_protected_config(config);
    let protected = syntax::protected_ranges(source, &config).ok()?;
    let model = crate::source_model::SourceModel::with_ranges(source, &config, &protected);
    let declarations = model.declarations();
    let mut group_depth = 0usize;
    for token in model
        .tokens()
        .iter()
        .filter(|token| token.span.start >= body)
    {
        use crate::source_model::SourceTokenKind;
        match token.kind {
            SourceTokenKind::OpenGroup => group_depth += 1,
            SourceTokenKind::CloseGroup => group_depth = group_depth.saturating_sub(1),
            _ => (),
        }
        let at = token.span.start;
        let Some((name, _)) = token.control(source) else {
            continue;
        };
        if name == "end" && syntax::env_at(source, at).is_some_and(|(env, _, _)| env == "document")
        {
            break;
        }
        if group_depth != 0
            || !source[..at]
                .rsplit_once('\n')
                .map_or(&source[..at], |(_, line)| line)
                .trim()
                .is_empty()
            || !source[token.span.end..]
                .lines()
                .next()
                .unwrap_or_default()
                .split('%')
                .next()
                .unwrap_or_default()
                .trim()
                .is_empty()
            || model
                .conditionals()
                .iter()
                .any(|condition| condition.span.contains(&at))
        {
            continue;
        }
        let replacement = |name: &str| {
            let declaration = declarations
                .iter()
                .rev()
                .find(|d| d.span.start < at && d.name == name)?;
            let signature = declaration.signature.as_ref()?;
            (signature.arguments == 0
                && !signature.optional_arguments
                && signature
                    .signature
                    .as_deref()
                    .unwrap_or_default()
                    .is_empty())
            .then(|| source[declaration.body.clone()].trim())
        };
        let Some(text) = replacement(name) else {
            continue;
        };
        let Some(loader) = input_at(text, 0) else {
            continue;
        };
        if loader.span.end != text.len()
            || !matches!(syntax::command_at(text, 0)?.0, "input" | "include")
        {
            continue;
        }
        let mut operand = loader.name.as_str();
        let mut filename = String::new();
        while let Some(slash) = operand.find('\\') {
            filename.push_str(&operand[..slash]);
            let (symbol, end) = syntax::command_at(operand, slash)?;
            let Some(value) =
                replacement(symbol).filter(|v| !v.contains(['\\', '{', '}', '#', '%']))
            else {
                break;
            };
            filename.push_str(value);
            operand = &operand[end..];
        }
        if operand.contains('\\') {
            continue;
        }
        filename.push_str(operand);
        let candidate = graph.root.parent()?.join(filename);
        if [candidate.with_added_extension("tex"), candidate]
            .iter()
            .any(|p| absolute(p, Path::new("")) == path)
        {
            return Some(at);
        }
    }
    None
}

fn mentions_short_verbs(source: &str) -> bool {
    source.contains("ShortVerb") || source.contains("ShortInline")
}

fn document_end_reader_end(source: &str, candidate_end: usize) -> usize {
    syntax::line_end(source, candidate_end)
}

fn short_verbs(prefix: &str, config: &Config) -> Option<Vec<char>> {
    syntax::final_short_verbs(prefix, &macro_protected_config(config))
}

fn root_marker(source: &str, config: &CompiledConfig) -> Result<Option<String>, String> {
    static ROOT: OnceLock<regex::Regex> = OnceLock::new();
    let compile = || {
        regex::Regex::new(r"(?im)^[\t \u{feff}]*%[\t ]*![\t ]*TEX[\t ]+root[\t ]*=[\t ]*([^\r\n]*)")
            .expect("valid root comment pattern")
    };
    let regex = ROOT.get_or_init(compile);
    for matched in regex.captures_iter(source) {
        let comment = matched
            .get(0)
            .expect("capture group zero spans the entire match");
        let percent = comment.start()
            + comment
                .as_str()
                .find('%')
                .expect("the root marker pattern requires a literal percent sign");
        // Validate only the prefix: later chapter text may require declarations
        // from this very root before its raw content can be parsed correctly.
        let prefix = &source[..comment.end()];
        let options = macro_protected_config(&config.config);
        let compiled = config.compiled_syntax();
        let Ok(ranges) = syntax::protected_ranges_with_syntax(prefix, &options, compiled) else {
            continue;
        };
        if syntax::is_protected(percent, &ranges) {
            continue;
        }
        let tokens = syntax::lex_layout_ranges(prefix, &options, compiled, &ranges)
            .map_err(|error| error.to_string())?;
        let mut depth = 0usize;
        let mut environments = 0usize;
        let mut real_comment = false;
        for token in tokens {
            match token.kind {
                TokenKind::OpenBrace | TokenKind::OpenBracket => depth += 1,
                TokenKind::CloseBrace | TokenKind::CloseBracket => depth = depth.saturating_sub(1),
                TokenKind::BeginEnvironment => environments += 1,
                TokenKind::EndEnvironment => environments = environments.saturating_sub(1),
                TokenKind::Comment if token.span.start == percent => {
                    real_comment = depth == 0 && environments == 0;
                }
                _ => (),
            }
        }
        if !real_comment {
            continue;
        }
        let name = matched[1].trim();
        let name = name
            .strip_prefix('"')
            .and_then(|name| name.strip_suffix('"'))
            .or_else(|| {
                name.strip_prefix('\'')
                    .and_then(|name| name.strip_suffix('\''))
            })
            .unwrap_or(name);
        if name.is_empty() {
            return Err("TEX root comment requires a file path".into());
        }
        return Ok(Some(name.to_owned()));
    }
    Ok(None)
}

fn literal_inputs(source: &str, config: &Config) -> Result<ParsedInputs, String> {
    let compiled = syntax::compile(&config.syntax)?;
    literal_inputs_with_syntax(source, config, &compiled)
}

fn macro_protected_config(config: &Config) -> Cow<'_, Config> {
    if config.protect.macro_bodies {
        Cow::Borrowed(config)
    } else {
        let mut options = config.clone();
        options.protect.macro_bodies = true;
        Cow::Owned(options)
    }
}

fn literal_inputs_with_syntax(
    source: &str,
    config: &Config,
    compiled: &syntax::CompiledSyntax,
) -> Result<ParsedInputs, String> {
    let options = macro_protected_config(config);
    let protected = syntax::protected_ranges_with_syntax(source, &options, compiled)
        .map_err(|error| error.to_string())?;
    let tokens = {
        syntax::lex_layout_ranges(source, &options, compiled, &protected)
            .map_err(|error| error.to_string())?
    };
    let mut inputs = Vec::new();
    let mut depth = 0usize;
    let mut skip_until = 0usize;
    let mut document_start = None;
    let mut document_class = None;
    let mut environments = 0usize;
    let mut conditions = 0usize;
    for token in tokens {
        if token.span.start < skip_until {
            continue;
        }
        match token.kind {
            TokenKind::OpenBrace | TokenKind::OpenBracket => depth += 1,
            TokenKind::CloseBrace | TokenKind::CloseBracket => depth = depth.saturating_sub(1),
            TokenKind::BeginEnvironment | TokenKind::EndEnvironment => {
                let (_, end) =
                    syntax::command_at(source, token.span.start).expect("environment command");
                let start = trivia_end(source, end);
                let document = syntax::balanced_end(source, start, b'{', b'}')
                    .is_some_and(|end| source[start + 1..end - 1].trim() == "document");
                if document {
                    if token.kind == TokenKind::BeginEnvironment && depth == 0 && conditions == 0 {
                        document_start.get_or_insert(token.span.start);
                    }
                } else if token.kind == TokenKind::BeginEnvironment {
                    environments += 1;
                } else {
                    environments = environments.saturating_sub(1);
                }
            }
            TokenKind::Command => {
                let Some((command, end)) = syntax::command_at(source, token.span.start) else {
                    continue;
                };
                match command {
                    "begingroup" | "bgroup" => depth += 1,
                    "endgroup" | "egroup" => depth = depth.saturating_sub(1),
                    "fi" => conditions = conditions.saturating_sub(1),
                    _ if syntax::is_condition_command(command, &options) => conditions += 1,
                    _ => (),
                }
                if matches!(command, "string" | "noexpand") {
                    let start = trivia_end(source, end);
                    skip_until = syntax::command_at(source, start).map_or(start, |(_, end)| end);
                    continue;
                }
                if conditions != 0
                    || !project_command(command)
                    || options.syntax.commands.contains_key(command)
                {
                    continue;
                }
                if let Some(input) = input_at(source, token.span.start) {
                    if command == "documentclass"
                        && depth == 0
                        && environments == 0
                        && document_start.is_none()
                    {
                        document_class.get_or_insert(if input.name == "standalone.cls" {
                            DocumentClass::Standalone
                        } else {
                            DocumentClass::Other
                        });
                    }
                    skip_until = input.span.end;
                    inputs.push(input);
                }
            }
            _ => (),
        }
    }
    Ok(ParsedInputs {
        document_class,
        inputs,
        document_start,
        protected_end: protected.last().map_or(0, |range| range.end),
    })
}

fn input_candidates(source: &str) -> impl Iterator<Item = Input> + '_ {
    memchr::memchr_iter(b'\\', source.as_bytes())
        .filter(|&start| {
            let rest = &source[start + 1..];
            match rest.as_bytes().first() {
                Some(b'i') => rest.starts_with("input") || rest.starts_with("include"),
                Some(b'd') => rest.starts_with("documentclass"),
                Some(b'L') => rest.starts_with("LoadClass") || rest.starts_with("LoadLetterOption"),
                Some(b'u') => rest.starts_with("usepackage"),
                Some(b's') => rest.starts_with("standaloneconfig"),
                Some(b'R') => rest.starts_with("RequirePackage"),
                _ => false,
            }
        })
        .filter_map(|start| input_at(source, start))
}

pub fn parallel_prefixes(source: &str) -> bool {
    source.len() >= LARGE_PROJECT_PREFIX && input_candidates(source).nth(7).is_some()
}

fn ignored_resource_input(input: &Input, command: &str, config: &SyntaxConfig) -> bool {
    matches!(command, "input" | "include")
        && input
            .name
            .split(',')
            .all(|name| ignored_input_extension(name, config))
}

fn ignored_input_extension(name: &str, config: &SyntaxConfig) -> bool {
    const RESOURCES: &[&str] = &[
        "svg", "png", "pdf", "jpg", "jpeg", "gif", "bmp", "webp", "tif", "tiff", "eps", "ps",
        "mp4", "m4v", "mov", "avi", "webm", "mp3", "wav", "ogg",
    ];
    Path::new(name.trim())
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            config.input_ignore_extensions.as_ref().map_or_else(
                || {
                    RESOURCES
                        .iter()
                        .any(|ignored| extension.eq_ignore_ascii_case(ignored))
                },
                |extensions| {
                    extensions.iter().any(|ignored| {
                        extension.eq_ignore_ascii_case(ignored.strip_prefix('.').unwrap_or(ignored))
                    })
                },
            )
        })
}

fn project_command(name: &str) -> bool {
    syntax::project_loader(name) || matches!(name, "includestandalone" | "standaloneconfig")
}

fn input_at(source: &str, start: usize) -> Option<Input> {
    let (command, end) = syntax::command_at(source, start)?;
    if !project_command(command) {
        return None;
    }
    let mut argument = trivia_end(source, end);
    if source.as_bytes().get(argument) == Some(&b'[')
        && matches!(
            command,
            "documentclass" | "LoadClass" | "usepackage" | "RequirePackage" | "includestandalone"
        )
    {
        argument = trivia_end(source, syntax::balanced_end(source, argument, b'[', b']')?);
    }
    let (name, finish) = if source.as_bytes().get(argument) == Some(&b'{') {
        let finish = syntax::balanced_end(source, argument, b'{', b'}')?;
        (source[argument + 1..finish - 1].trim(), finish)
    } else if command == "input" && source.as_bytes().get(argument) == Some(&b'\\') {
        let finish = syntax::command_at(source, argument)?.1;
        (&source[argument..finish], finish)
    } else if command == "input" {
        let finish = source[argument..]
            .find(|character: char| character.is_whitespace() || "\\{}%".contains(character))
            .map_or(source.len(), |offset| argument + offset);
        (&source[argument..finish], finish)
    } else {
        return None;
    };
    let extension = match command {
        "documentclass" | "LoadClass" | "LoadClassWithOptions" => Some("cls"),
        "usepackage" | "RequirePackage" | "RequirePackageWithOptions" => Some("sty"),
        "LoadLetterOptions" => Some("lco"),
        _ => None,
    };
    if command == "standaloneconfig" {
        return Some(Input {
            name: String::new(),
            span: start..finish,
        });
    }
    (!name.is_empty()
        && !name.contains(['{', '}', '%', '#'])
        && (matches!(command, "input" | "include") || !name.contains('\\')))
    .then(|| Input {
        name: if command == "LoadLetterOption" {
            format!("{name}.lco")
        } else if let Some(extension) = extension {
            name.split(',')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(|part| {
                    if extension == "lco"
                        || Path::new(part)
                            .extension()
                            .is_none_or(|ext| ext != extension)
                    {
                        format!("{part}.{extension}")
                    } else {
                        part.to_owned()
                    }
                })
                .collect::<Vec<_>>()
                .join(",")
        } else {
            name.to_owned()
        },
        span: start..finish,
    })
}

fn trivia_end(source: &str, mut cursor: usize) -> usize {
    loop {
        while source
            .as_bytes()
            .get(cursor)
            .is_some_and(u8::is_ascii_whitespace)
        {
            cursor += 1;
        }
        if source.as_bytes().get(cursor) != Some(&b'%') {
            return cursor;
        }
        cursor = source[cursor..]
            .find('\n')
            .map_or(source.len(), |offset| cursor + offset + 1);
    }
}
