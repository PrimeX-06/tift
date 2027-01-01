use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::code_layout::{Expl3Mode, MacroMode};
use crate::config::{
    EngineProfile, ProjectConfig, ProjectDocumentEnd, ProtectConfig, SyntaxConfig,
};
use crate::source::character_reader::{CharacterScopes, CharacterState, physical_line_end};
use crate::source::dependencies::SourceRevision;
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
mod blocks;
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
            self.encoding_slots(source.codec())?
                .import
                .get_or_init(|| Arc::new(ImportSource::new(Arc::clone(&source.text)))),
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
    fn new(text: Arc<String>) -> Self {
        Self {
            candidates: input_candidates(&text).collect(),
            may_contain_document_end: text.contains("document") && text.contains(r"\end"),
            text,
            document_end_index: OnceLock::new(),
            loaders: OnceLock::new(),
        }
    }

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
        let slot = slots.get(path).cloned().unwrap_or_else(|| {
            if self.window.is_some() {
                SourceWindow::admit(&mut slots);
            }
            Arc::clone(slots.entry(path.to_owned()).or_default())
        });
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
    ReaderRoot(PathBuf),
    Siblings(PathBuf),
}

#[derive(Default)]
pub struct ProjectSnapshot {
    chapter_context: bool,
    chapter_threads: Option<usize>,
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

    pub(super) const fn with_chapter_threads(mut self, threads: Option<usize>) -> Self {
        self.chapter_threads = threads;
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
                if self.sources.window.is_some()
                    && source.contains(r"\documentclass")
                    && resolver.has_line_reader(path, &file, config)
                {
                    return Ok(ProjectDependency::ReaderRoot(root));
                }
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
        let pool = if !all_members && source.len() >= LARGE_PROJECT_PREFIX {
            crate::cli::worker_pool(self.chapter_threads, 6)?
        } else {
            None
        };
        for main in roots {
            let build = || {
                self.run_root(
                    main,
                    config,
                    HashSet::from([path.to_owned()]),
                    all_members,
                    Some(path),
                    &mut |_, _, _| {},
                )
            };
            match pool
                .as_ref()
                .map_or_else(build, |pool| pool.install(build))?
            {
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
                        return Ok(self.figure_dependency(path, main));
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

    fn figure_dependency(&self, path: &Path, main: &Path) -> ProjectDependency {
        if self.reports.is_some() {
            eprintln!(
                "trace: {}: standalone figure referenced by {}; using figure preamble",
                path.display(),
                main.display()
            );
        }
        ProjectDependency::Root(path.to_owned())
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
                return Ok(self.figure_dependency(path, main));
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

    pub(super) fn reader_members(
        &self,
        root: &Path,
        config: &Arc<CompiledConfig>,
    ) -> Result<Vec<PathBuf>, String> {
        let graph = self.declared_graph(root, config)?;
        Ok(graph
            .files
            .iter()
            .filter(|(_, file)| graph.versions.has_verbatim(file.imports.entry))
            .map(|(path, _)| path.clone())
            .collect())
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
            ProjectDependency::ReaderRoot(root) => Some(self.declared_graph(root, &base)?),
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
                &mut |path, options, imports| {
                    if let Some(ready) = ready.as_mut()
                        && let Ok(config) = compiled_states.resolve(&base, options, Some(imports))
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
        ready: &mut ProjectReady<'_>,
    ) -> Result<Arc<PreparedGraph>, String> {
        match self.run_root(root, base, selected, all_members, None, ready)? {
            RootResult::Complete(graph) => Ok(graph),
            RootResult::Chapter(..) => unreachable!("full project requested"),
        }
    }

    fn selected_key(&self, root: &Path, selected: &HashSet<PathBuf>) -> Option<blake3::Hash> {
        (self.sources.buffer.get().is_none() && selected.len() == 1)
            .then(|| selected.iter().next())
            .flatten()
            .filter(|path| {
                path.as_path() != root
                    || self.sources.window.is_none()
                        && self
                            .sources
                            .read(root)
                            .is_ok_and(|file| parallel_prefixes(&file.text))
            })
            .map(|path| blake3::hash(path.as_os_str().as_encoded_bytes()))
    }

    fn chapter_key(&self, path: &Path, graph: &mut InputGraph) -> Option<String> {
        let input = self.sources.read(path).ok()?;
        if !graph.all_members && input.text.len() < LARGE_PROJECT_PREFIX {
            return None;
        }
        graph.open_cache();
        let cache = graph.cache.as_ref()?;
        let kind = declared::CHAPTER_KEY
            + u8::from(self.sources.buffer.get().is_some())
            + 2 * u8::from(graph.all_members);
        Some(cache.key(
            kind,
            &[
                blake3::hash(path.as_os_str().as_encoded_bytes()),
                blake3::hash(input.encoding().as_bytes()),
            ],
        ))
    }

    fn begin_graph(
        &self,
        selected: HashSet<PathBuf>,
        all_members: bool,
        lazy_children: bool,
    ) -> InputGraph {
        let mut graph = InputGraph {
            all_members,
            lazy_children,
            selected,
            metrics: self.reports.as_ref().map(|_| ProjectMetrics::default()),
            trace: self.reports.as_ref().map(|_| Box::new(ProjectTrace::new())),
            ..Default::default()
        };
        if graph.trace.is_some() {
            graph.export_index.input.trace_reader();
        }
        graph
    }

    fn run_root(
        &self,
        root: &Path,
        base: &Arc<CompiledConfig>,
        selected: HashSet<PathBuf>,
        all_members: bool,
        chapter: Option<&Path>,
        ready: &mut ProjectReady<'_>,
    ) -> Result<RootResult, String> {
        let mut context = self.context();
        context.project = base.config.project.clone();
        let cache_enabled = self.cache_enabled && base.config.cache.enabled;
        let selected_cache_key = (cache_enabled && !all_members)
            .then(|| self.selected_key(root, &selected))
            .flatten();
        let mut graph = self.begin_graph(selected, all_members, chapter.is_some());
        if cache_enabled && chapter.is_none() && (all_members || selected_cache_key.is_some()) {
            graph.cache_complete_graph = all_members || !graph.selected.contains(root);
            graph.cache = ProjectCache::open(root, &base.config);
            if let Some(mut saved) = graph.cache.as_mut().and_then(|cache| {
                declared::restore(cache, &context.sources, selected_cache_key.as_slice())
            }) {
                saved.readers =
                    PendingReaders::for_selection(all_members, &graph.selected, &saved.files);
                return Ok(RootResult::Complete(Arc::new(saved)));
            }
        } else if cache_enabled {
            graph.pending_cache = Some((root.to_owned(), Arc::clone(base)));
        }
        let chapter_key = chapter
            .filter(|_| cache_enabled && self.sources.window.is_none())
            .and_then(|path| self.chapter_key(path, &mut graph));
        if let (Some(key), Some(cache), Some(path)) = (&chapter_key, &mut graph.cache, chapter)
            && let Some(saved) =
                declared::restore_chapter(cache, key, &self.sources, base, &mut graph.replay, path)
        {
            return Ok(saved);
        }
        if graph.cache.is_some()
            && self.sources.window.is_none()
            && base.config.code.expl3 == Expl3Mode::default()
            && base.config.code.macro_bodies == MacroMode::default()
        {
            graph.replay.enable_segments(&base.config);
        }
        let source = self
            .sources
            .import(root, base.config.project.codec(root, None))?;
        let chapter_config = context.expand_root(root, source, base, &mut graph, chapter, ready)?;
        let fingerprint = cache_enabled.then(|| graph.source.revisions().raw.finalize());
        if let Some(options) = chapter_config {
            let path = chapter.expect("only a chapter query can return chapter options");
            if let Some(reports) = &self.reports {
                reports.finish(root, &mut graph);
                eprintln!("trace: chapter-ready: {}", path.display());
            }
            if let (Some(key), Some(hash)) = (chapter_key, fingerprint) {
                declared::store_chapter(&mut graph, &context, path, key, hash);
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
        let decoded = std::mem::take(&mut graph.decoded_hashes);
        let replay = std::mem::take(&mut graph.replay);
        let mut prepared = graph.freeze(root, fingerprint);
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
                    &mut prepared,
                    decoded,
                    replay,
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
        ready: &mut ProjectReady<'_>,
    ) -> Result<Option<Arc<CompiledConfig>>, String> {
        let engine = base.config.project.engine.resolve(&source.text);
        graph.source.engine = engine;
        let mut compiled = Cow::Borrowed(base.as_ref());
        if base.config.project.engine != engine {
            compiled.to_mut().config.project.engine = engine;
        }
        let reader = compiled.config.for_declaration_reader();
        let mut chapter_config = None;
        let expand = |schedule: Option<&dyn Fn(Arc<ProtectionRun>)>| {
            let result = self.expand_inputs(
                root,
                source,
                (&compiled, &reader),
                graph,
                schedule,
                &mut |path, options, imports| {
                    if chapter == Some(path) {
                        chapter_config = options.compile(base, Some(imports)).ok();
                    }
                    ready(path, options, imports);
                    chapter_config.is_some()
                },
            );
            if let Some(run) = &graph.protection_run {
                run.cancel();
            }
            result
        };
        if rayon::current_thread_index().is_some() && rayon::current_num_threads() >= 3 {
            rayon::in_place_scope_fifo(|scope| {
                expand(Some(&|run| scope.spawn_fifo(move |_| run.fill())))
            })?;
        } else {
            expand(None)?;
        }
        if let Some(run) = graph.protection_run.take()
            && let Some(metrics) = &mut graph.metrics
        {
            run.record_work(metrics);
        }
        graph.source.prediction = Default::default();
        graph.dynamic_inputs = None;
        graph.raw_prefix = None;
        graph.raw_declarations = None;
        graph.raw_restart = None;
        graph.source.full.finish();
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
type ProjectReady<'a> = dyn FnMut(&Path, &Arc<ProjectSemanticState>, ImportView<'_>) + 'a;
type CaptureReady<'a> = dyn FnMut(&Path, &Arc<ProjectSemanticState>, ImportView<'_>) -> bool + 'a;

#[derive(Default)]
struct CompiledStates(Mutex<HashMap<(usize, u64), Vec<CompiledState>>>);

struct CompiledState {
    base: Arc<CompiledConfig>,
    options: Arc<ProjectSemanticState>,
    imports: Option<FileImports>,
    slot: CompiledStateSlot,
}

impl CompiledStates {
    fn resolve(
        &self,
        base: &Arc<CompiledConfig>,
        options: &Arc<ProjectSemanticState>,
        file: Option<ImportView<'_>>,
    ) -> Result<Arc<CompiledConfig>, String> {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let imports = file.map(|view| view.file);
        let key = (options, imports);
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
                    Arc::ptr_eq(&state.base, base)
                        && key == (&state.options, state.imports.as_ref())
                })
                .map(|hit| Arc::clone(&hit.slot));
            let slot = hit.unwrap_or_else(|| {
                let slot = CompiledStateSlot::default();
                bucket.push(CompiledState {
                    base: Arc::clone(base),
                    options: Arc::clone(options),
                    imports: imports.cloned(),
                    slot: Arc::clone(&slot),
                });
                slot
            });
            drop(states);
            slot
        };
        slot.get_or_init(|| options.compile(base, file)).clone()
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
    #[serde(skip)]
    readers: Mutex<PendingReaders>,
    #[serde(skip)]
    preamble_readers: OnceLock<Box<PreambleReaders>>,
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

#[derive(Default)]
struct PendingReaders {
    remaining: Option<usize>,
    cursor: Option<Box<PreparedCursor>>,
    raw: Option<Box<PreparedCursor>>,
}

#[derive(Default)]
struct PreparedCursor {
    prefix: PrefixBuffer,
    declarations: syntax::DeclarationIndex,
}

impl PreparedCursor {
    fn read(
        &mut self,
        source: &SourceTape,
        end: usize,
        config: &Config,
        raw: bool,
    ) -> Result<Config, crate::FormatError> {
        let text = if raw {
            source.original_prefix(end, &mut self.prefix)
        } else {
            source.prepared_prefix(end, &mut self.prefix)
        };
        self.declarations
            .offer_prefix(self.declarations.published_revision());
        syntax::infer_declaration_config_indexed(&text, config, &mut self.declarations)
            .map(|(options, _, _)| options)
    }
}

#[derive(Default)]
struct PrefixBuffer {
    end: usize,
    text: String,
}

impl PendingReaders {
    fn for_selection(
        all_members: bool,
        selected: &HashSet<PathBuf>,
        files: &HashMap<PathBuf, FileState>,
    ) -> Mutex<Self> {
        let remaining = if all_members {
            files
                .values()
                .filter(|file| file.options.get().is_none())
                .count()
        } else {
            selected
                .iter()
                .filter_map(|path| files.get(path))
                .filter(|file| file.options.get().is_none())
                .count()
        };
        Mutex::new(Self {
            remaining: Some(remaining),
            ..Self::default()
        })
    }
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
    path_reads: declared::PathReads,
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

#[derive(Clone, Debug)]
struct FileSpan {
    text: Arc<String>,
    bytes: Range<usize>,
    local_end: usize,
    start: usize,
    contiguous_from: usize,
}

impl FileSpan {
    fn end(&self) -> usize {
        self.start + self.bytes.len()
    }

    fn text(&self) -> &str {
        &self.text[self.bytes.clone()]
    }
}

#[derive(Clone, Debug, Default)]
struct FileSegments {
    local: String,
    spans: Vec<FileSpan>,
    verified_through: usize,
    joined: OnceLock<String>,
}

impl FileSegments {
    fn len(&self) -> usize {
        self.spans.last().map_or(self.local.len(), |last| {
            last.end() + (self.local.len() - last.local_end)
        })
    }

    fn tail(&self) -> &str {
        match self.spans.last() {
            Some(last) if last.local_end == self.local.len() => last.text(),
            Some(last) => &self.local[last.local_end..],
            None => &self.local,
        }
    }

    fn push_local(&mut self, suffix: &str) {
        if let Some(last) = self.spans.last()
            && self.verified_through == self.len()
            && last.text[last.bytes.end + (self.local.len() - last.local_end)..].starts_with(suffix)
        {
            self.verified_through += suffix.len();
        }
        self.local.push_str(suffix);
    }

    fn push_file(&mut self, text: Arc<String>, bytes: Range<usize>) {
        let start = self.len();
        let mut contiguous_from = start;
        if let Some(last) = self.spans.last_mut() {
            let gap = self.local.len() - last.local_end;
            if Arc::ptr_eq(&last.text, &text)
                && last.bytes.end.checked_add(gap) == Some(bytes.start)
                && self.verified_through == start
            {
                if gap == 0 {
                    self.verified_through = start + bytes.len();
                    last.bytes.end = bytes.end;
                    return;
                }
                contiguous_from = last.contiguous_from;
            }
        } else if let Some(offset) = bytes.start.checked_sub(start)
            && text.get(offset..bytes.start) == Some(self.local.as_str())
        {
            contiguous_from = 0;
        }
        self.verified_through = start + bytes.len();
        self.spans.push(FileSpan {
            text,
            bytes,
            local_end: self.local.len(),
            start,
            contiguous_from,
        });
    }

    fn preview_range(&self, suffix: &str) -> Option<Range<usize>> {
        let last = self.spans.last()?;
        if last.contiguous_from != 0 || self.verified_through != self.len() {
            return None;
        }
        let start = last.bytes.start.checked_sub(last.start)?;
        let boundary = start.checked_add(self.len())?;
        let end = boundary.checked_add(suffix.len())?;
        (last.text.get(boundary..end)? == suffix).then_some(start..end)
    }

    fn borrowed(&self, bytes: Range<usize>) -> Option<&str> {
        if let Some(text) = self.joined.get() {
            return text.get(bytes);
        }
        let count = self.spans.partition_point(|span| span.start < bytes.end);
        let Some(last) = self.spans[..count].last() else {
            return self.local.get(bytes);
        };
        if bytes.start >= last.end() {
            let skipped = last.end() - last.local_end;
            return self.local.get(bytes.start - skipped..bytes.end - skipped);
        }
        if bytes.start < last.contiguous_from {
            return None;
        }
        let end = last.bytes.start.checked_add(bytes.end - last.start)?;
        let start = end.checked_sub(bytes.len())?;
        if bytes.end > last.end()
            && (count != self.spans.len() || bytes.end > self.verified_through)
        {
            if bytes.end == self.len() {
                return None;
            }
            let gap = bytes.end - last.end();
            if last.text.get(last.bytes.end..end)?
                != self.local.get(last.local_end..last.local_end + gap)?
            {
                return None;
            }
        }
        last.text.get(start..end)
    }

    fn is_char_boundary(&self, position: usize) -> bool {
        let index = self.spans.partition_point(|span| span.end() <= position);
        if let Some(span) = self.spans.get(index)
            && span.start <= position
        {
            return span.text().is_char_boundary(position - span.start);
        }
        let skipped = self.spans[..index]
            .last()
            .map_or(0, |span| span.end() - span.local_end);
        self.local.is_char_boundary(position - skipped)
    }

    fn visit<'source>(&'source self, bytes: Range<usize>, mut visit: impl FnMut(&'source str)) {
        let mut cursor = bytes.start;
        let index = self.spans.partition_point(|span| span.end() <= cursor);
        let mut skipped = self.spans[..index]
            .last()
            .map_or(0, |span| span.end() - span.local_end);
        for span in &self.spans[index..] {
            if span.start >= bytes.end {
                break;
            }
            if cursor < span.start {
                visit(&self.local[cursor - skipped..span.local_end]);
                cursor = span.start;
            }
            let end = span.end().min(bytes.end);
            visit(&span.text()[cursor - span.start..end - span.start]);
            if end == bytes.end {
                return;
            }
            cursor = end;
            skipped = cursor - span.local_end;
        }
        if cursor < bytes.end {
            visit(&self.local[cursor - skipped..bytes.end - skipped]);
        }
    }

    fn materialize(&mut self, extra: usize) -> &mut String {
        if let Some(first) = self.spans.first() {
            let total = self.len();
            let prefix = first.local_end;
            let tail = if prefix == 0 {
                std::mem::take(&mut self.local)
            } else {
                self.local.split_off(prefix)
            };
            self.local.reserve(total - prefix + extra);
            let mut cursor = 0;
            for span in self.spans.drain(..) {
                let next = span.local_end - prefix;
                self.local.push_str(&tail[cursor..next]);
                self.local.push_str(span.text());
                cursor = next;
            }
            self.local.push_str(&tail[cursor..]);
            debug_assert_eq!(self.local.len(), total);
        }
        &mut self.local
    }

    fn text(&self) -> &str {
        if self.spans.is_empty() {
            return &self.local;
        }
        if let Some(text) = self.borrowed(0..self.len()) {
            return text;
        }
        self.joined.get_or_init(|| {
            let mut text = String::with_capacity(self.len());
            self.visit(0..self.len(), |part| text.push_str(part));
            text
        })
    }
}

impl std::fmt::Display for FileSegments {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut result = Ok(());
        self.visit(0..self.len(), |part| {
            if result.is_ok() {
                result = formatter.write_str(part);
            }
        });
        result
    }
}

#[derive(Clone, Debug, serde::Deserialize)]
#[serde(from = "String")]
enum SegmentStorage {
    Owned { text: String, end: usize },
    Shared { text: Arc<String>, end: usize },
    Files(Box<FileSegments>),
}

impl Default for SegmentStorage {
    fn default() -> Self {
        String::new().into()
    }
}

impl From<String> for SegmentStorage {
    fn from(text: String) -> Self {
        Self::Owned {
            end: text.len(),
            text,
        }
    }
}

impl std::ops::Deref for SegmentStorage {
    type Target = str;

    fn deref(&self) -> &str {
        match self {
            Self::Owned { text, end } => &text[..*end],
            Self::Shared { text, end } => &text[..*end],
            Self::Files(files) => files.text(),
        }
    }
}

impl PartialEq for SegmentStorage {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl serde::Serialize for SegmentStorage {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if let Self::Files(files) = self {
            return serializer.collect_str(files);
        }
        serializer.serialize_str(self)
    }
}

impl SegmentStorage {
    fn len(&self) -> usize {
        match self {
            Self::Owned { end, .. } | Self::Shared { end, .. } => *end,
            Self::Files(files) => files.len(),
        }
    }

    fn visit<'source>(&'source self, bytes: Range<usize>, mut visit: impl FnMut(&'source str)) {
        if bytes.is_empty() {
            return;
        }
        if let Self::Files(files) = self {
            files.visit(bytes, visit);
        } else {
            visit(&self[bytes]);
        }
    }

    fn adopt_view(&mut self) {
        if let Self::Files(files) = self {
            if let Some(text) = files.joined.take() {
                *self = text.into();
            } else if files.spans.is_empty() {
                *self = std::mem::take(&mut files.local).into();
            }
        }
    }

    fn finish(&mut self) {
        self.adopt_view();
        if let Self::Owned { text, end } = self {
            if text.len() > *end {
                text.truncate(*end);
                if text.capacity() > end.saturating_mul(2).max(64 * 1024) {
                    text.shrink_to_fit();
                }
            }
        } else if let Self::Shared { text, end } = self {
            if let Some(buffer) = Arc::get_mut(text) {
                buffer.truncate(*end);
                if buffer.capacity() > end.saturating_mul(2) {
                    buffer.shrink_to_fit();
                }
            } else if *end < text.len() {
                *self = text[..*end].to_owned().into();
            }
        }
    }

    fn capacity(&self) -> usize {
        match self {
            Self::Owned { text, .. } => text.capacity(),
            Self::Shared { text, .. } => text.capacity(),
            Self::Files(files) => {
                size_of::<FileSegments>()
                    + files.local.capacity()
                    + files.spans.capacity() * size_of::<FileSpan>()
                    + files.joined.get().map_or(0, String::capacity)
            }
        }
    }

    fn push_str(&mut self, suffix: &str, offered: Option<(Arc<String>, usize)>) {
        if suffix.is_empty() {
            return;
        }
        self.adopt_view();
        if let Self::Owned { text, end } = self
            && text.len() > *end
        {
            if text[*end..].starts_with(suffix) {
                *end += suffix.len();
                return;
            }
            text.truncate(*end);
        }
        if let Some((text, offset)) = offered
            && text
                .get(offset..offset.saturating_add(suffix.len()))
                .is_some_and(|original| std::ptr::eq(original, suffix))
            && !matches!(self, Self::Shared { .. })
        {
            if let Self::Owned { text: local, .. } = self {
                *self = Self::Files(Box::new(FileSegments {
                    local: std::mem::take(local),
                    ..Default::default()
                }));
            }
            if let Self::Files(files) = self {
                files.push_file(text, offset..offset + suffix.len());
                return;
            }
        }
        match self {
            Self::Owned { text, end } => {
                text.push_str(suffix);
                *end = text.len();
            }
            Self::Files(files) => files.push_local(suffix),
            Self::Shared { text, end } if text[*end..].starts_with(suffix) => {
                *end += suffix.len();
            }
            Self::Shared { text, end } => {
                let mut owned = String::with_capacity(*end + suffix.len());
                owned.push_str(&text[..*end]);
                owned.push_str(suffix);
                *self = owned.into();
            }
        }
    }

    fn preview<'a>(&'a mut self, suffix: &'a str) -> SourceSegments<'a> {
        self.adopt_view();
        let window = match self {
            Self::Files(files) => files.preview_range(suffix),
            _ => None,
        };
        match (self, window) {
            (Self::Files(files), Some(window)) => SourceSegments {
                boundary: files.len(),
                prefix: PreviewStorage::Borrowed(&files.spans[0].text[window]),
                suffix,
            },
            (Self::Shared { text, end }, _) => SourceSegments {
                prefix: if text[*end..].starts_with(suffix) {
                    PreviewStorage::Borrowed(&text[..*end + suffix.len()])
                } else {
                    PreviewStorage::Shared(&text[..*end])
                },
                suffix,
                boundary: *end,
            },
            (storage, _) => SourceSegments {
                boundary: storage.len(),
                prefix: PreviewStorage::Local(storage),
                suffix,
            },
        }
    }
}

enum SegmentOffer {
    File(Arc<String>, usize),
    Joined(String),
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct SourceTape {
    engine: EngineProfile,
    full: SegmentStorage,
    #[serde(skip)]
    offered: Option<SegmentOffer>,
    #[serde(skip)]
    ledger: Option<Box<SegmentLedger>>,
    #[serde(skip)]
    inference_receipt: Option<blake3::Hash>,
    #[serde(skip)]
    raw_receipt: Option<blake3::Hash>,
    #[serde(skip)]
    prediction: (std::sync::Weak<ProtectionRun>, usize),
    #[serde(skip)]
    projection: OnceLock<String>,
    #[serde(skip)]
    unshifted: Option<(SourceRevision, usize)>,
    #[serde(skip)]
    whitespace_tail: usize,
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
    fn len(&self) -> usize {
        self.full.len()
    }

    fn ends_with(&self, character: char) -> bool {
        match &self.full {
            SegmentStorage::Files(files) => files.tail().ends_with(character),
            text => text.ends_with(character),
        }
    }

    fn is_char_boundary(&self, position: usize) -> bool {
        match &self.full {
            SegmentStorage::Files(files) => files.is_char_boundary(position),
            text => text.is_char_boundary(position),
        }
    }

    fn borrowed(&self, bytes: Range<usize>) -> Option<&str> {
        match &self.full {
            SegmentStorage::Files(files) => files.borrowed(bytes),
            text => text.get(bytes),
        }
    }

    fn slice(&self, bytes: Range<usize>) -> Option<Cow<'_, str>> {
        if bytes.start > bytes.end || bytes.end > self.len() {
            return None;
        }
        if let Some(text) = self.borrowed(bytes.clone()) {
            return Some(Cow::Borrowed(text));
        }
        if !self.is_char_boundary(bytes.start) || !self.is_char_boundary(bytes.end) {
            return None;
        }
        let mut result = String::with_capacity(bytes.len());
        self.full.visit(bytes, |fragment| result.push_str(fragment));
        Some(Cow::Owned(result))
    }

    fn mentions_short_verbs(&self) -> bool {
        let mut found = false;
        let mut start = 0;
        self.full.visit(0..self.len(), |part| {
            if !found {
                let end = start + part.len();
                let tail = part.len().saturating_sub(b"ShortInline".len() - 1);
                found = mentions_short_verbs(part)
                    || memchr::memchr_iter(b'S', &part.as_bytes()[tail..]).any(|offset| {
                        let at = start + tail + offset;
                        [b"ShortVerb".as_slice(), b"ShortInline"]
                            .into_iter()
                            .any(|name| at + name.len() > end && self.matches_at(at, name))
                    });
                start = end;
            }
        });
        found
    }

    fn matches_since(&self, start: usize, text: &str) -> bool {
        if self.len() != text.len() || !self.is_char_boundary(start) {
            return false;
        }
        self.matches_at(start, &text.as_bytes()[start..])
    }

    fn matches_at(&self, start: usize, expected: &[u8]) -> bool {
        let Some(limit) = start.checked_add(expected.len()) else {
            return false;
        };
        if !self.is_char_boundary(start) || !self.is_char_boundary(limit) {
            return false;
        }
        let mut offset = 0;
        let mut matches = true;
        self.full.visit(start..limit, |part| {
            let end = offset + part.len();
            matches &= expected[offset..end] == *part.as_bytes();
            offset = end;
        });
        matches
    }

    fn offer_file(&mut self, text: &Arc<String>, start: usize, segment: &str) {
        self.offered = (segment.len() >= 1024
            && segment.len() >= text.len() / 4
            && !matches!(self.full, SegmentStorage::Shared { .. }))
        .then(|| SegmentOffer::File(Arc::clone(text), start));
    }

    fn valid_offsets(&self) -> bool {
        let mut previous = 0;
        let mut inferred = 0;
        for entry in &self.compacted {
            let range = &entry.source;
            if range.start < previous
                || range.is_empty()
                || !self.is_char_boundary(range.start)
                || !self.is_char_boundary(range.end)
            {
                return false;
            }
            inferred += range.start - previous + 1;
            if entry.inference_end != inferred {
                return false;
            }
            previous = range.end;
        }
        true
    }

    const fn has_compactions(&self) -> bool {
        !self.compacted.is_empty()
    }

    fn whitespace_protection(
        &self,
        declarations: &syntax::DeclarationIndex,
        config: &Config,
    ) -> Option<Arc<Vec<Range<usize>>>> {
        let first = self.compacted.first()?;
        let saved = declarations.published_revision()?;
        let end = if saved.end <= first.source.start {
            saved.end
        } else {
            let (projected, raw_end) = self.unshifted?;
            if projected != saved {
                return None;
            }
            raw_end
        };
        if !self.is_char_boundary(end) {
            return None;
        }
        let unverified = self.len().checked_sub(self.whitespace_tail)?;
        if end < unverified {
            let mut whitespace = true;
            self.full.visit(end..unverified, |part| {
                whitespace &= part.as_bytes().iter().all(u8::is_ascii_whitespace);
            });
            if !whitespace {
                return None;
            }
        }
        if saved.end <= first.source.start {
            if !declarations.allows_whitespace_append() {
                return None;
            }
            if self.trusted_inference(declarations) != Some(saved) {
                saved.suffix(&self.slice(0..saved.end)?)?;
            }
        }
        declarations.protected_revision(saved, config)
    }

    fn revisions(&mut self) -> &mut SegmentLedger {
        if self.ledger.is_none() {
            let mut ledger = Box::<SegmentLedger>::default();
            self.full.visit(0..self.len(), |part| {
                ledger.raw.update(part.as_bytes());
            });
            if self.has_compactions() {
                let mut projected = Box::<blake3::Hasher>::default();
                self.inference_chunks(0, self.len(), |part| {
                    projected.update(part.as_bytes());
                });
                ledger.projected = Some(projected);
            }
            self.ledger = Some(ledger);
        }
        self.ledger
            .as_deref_mut()
            .expect("initialized source ledger")
    }

    fn trusted_inference(&self, reader: &syntax::DeclarationIndex) -> Option<SourceRevision> {
        reader
            .published_revision()
            .filter(|revision| self.inference_receipt == Some(revision.digest))
    }

    fn exact_protection(
        &self,
        reader: &syntax::DeclarationIndex,
        config: &Config,
    ) -> Option<Arc<Vec<Range<usize>>>> {
        let revision = self.trusted_inference(reader)?;
        if self.has_compactions() || revision.end != self.len() {
            return None;
        }
        reader.protected_revision(revision, config)
    }

    fn trusted_raw(
        &self,
        index: &crate::source_model::ProjectExportIndex,
    ) -> Option<SourceRevision> {
        index
            .input
            .revision()
            .filter(|revision| self.raw_receipt == Some(revision.digest))
    }

    fn replace_storage(&mut self, text: impl Into<SegmentStorage>) {
        self.inference_receipt = None;
        self.raw_receipt = None;
        self.full = text.into();
        self.offered = None;
        self.projection.take();
        self.ledger = None;
        self.unshifted = None;
        self.whitespace_tail = 0;
        self.prediction = Default::default();
    }

    const fn track_whitespace(&mut self, source: &str) {
        let head = source.trim_ascii_end().len();
        if head == 0 {
            self.whitespace_tail += source.len();
        } else {
            self.whitespace_tail = source.len() - head;
        }
    }

    fn append_storage(&mut self, source: &str, compact: bool) {
        let offered = match self.offered.take() {
            Some(SegmentOffer::Joined(text)) => {
                debug_assert_eq!(text.get(self.len()..), Some(source));
                self.full = text.into();
                return;
            }
            Some(SegmentOffer::File(text, start)) => Some((text, start)),
            None => None,
        };
        let offered = offered.filter(|_| {
            compact
                || match &self.full {
                    SegmentStorage::Owned { end, .. } => *end == 0 || self.has_compactions(),
                    SegmentStorage::Files(files) => files.joined.get().is_none(),
                    SegmentStorage::Shared { .. } => false,
                }
        });
        self.full.push_str(source, offered);
    }

    fn extend_projection(&mut self, suffix: &str) {
        if self.projection.get().is_some() {
            let boundary = self.inference_len();
            let text = self.projection.get_mut().expect("initialized projection");
            stage_suffix(text, boundary, suffix);
        }
    }

    fn append(&mut self, source: &str) {
        if self.has_compactions() {
            self.track_whitespace(source);
        }
        if let Some(ledger) = &mut self.ledger {
            ledger.commit(source, false);
        }
        self.extend_projection(source);
        self.append_storage(source, false);
    }

    fn append_compacted(&mut self, source: &str) {
        self.track_whitespace(source);
        let start = self.full.len();
        let inference_end = self.inference_len() + 1;
        if let Some(ledger) = &mut self.ledger {
            ledger.commit(source, true);
        }
        self.extend_projection("\n");
        self.append_storage(source, true);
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
            self.full.visit(start..entry.source.start, &mut visit);
            visit("\n");
            start = entry.source.end;
        }
        self.full.visit(start..end, visit);
    }

    fn inference(&self) -> &str {
        if !self.has_compactions() {
            return &self.full;
        }
        self.projected_text(0)
    }

    fn projected_text(&self, reserve: usize) -> &str {
        let boundary = self.inference_len();
        let text = self.projection.get_or_init(|| {
            let mut text = String::with_capacity(boundary + reserve);
            self.inference_chunks(0, self.len(), |chunk| text.push_str(chunk));
            text
        });
        &text[..boundary]
    }

    fn original_prefix<'a>(&'a self, end: usize, buffer: &'a mut PrefixBuffer) -> Cow<'a, str> {
        if let Some(text) = self.borrowed(0..end) {
            return Cow::Borrowed(text);
        }
        if buffer.end < end {
            buffer.text.reserve(end - buffer.end);
            self.full
                .visit(buffer.end..end, |part| buffer.text.push_str(part));
            buffer.end = end;
        }
        Cow::Borrowed(&buffer.text[..end])
    }

    fn prepared_prefix<'a>(&'a self, end: usize, buffer: &'a mut PrefixBuffer) -> Cow<'a, str> {
        if self.projection.get().is_some() {
            return self.inference_prefix(end);
        }
        let index = self
            .compacted
            .partition_point(|entry| entry.source.end <= end);
        let canonical = self
            .compacted
            .get(index)
            .map_or(end, |entry| end.min(entry.source.start));
        if index == 0 && canonical == end {
            return self.original_prefix(end, buffer);
        }
        let length = self.compacted[..index].last().map_or(canonical, |entry| {
            entry.inference_end + (canonical - entry.source.end)
        });
        if buffer.end < canonical {
            buffer.text.truncate(self.inference_boundary(buffer.end));
            buffer.text.reserve(length - buffer.text.len());
            self.inference_chunks(buffer.end, canonical, |part| buffer.text.push_str(part));
            buffer.end = canonical;
        }
        if canonical < end && buffer.end == canonical {
            buffer.text.truncate(length);
            self.full
                .visit(canonical..end, |part| buffer.text.push_str(part));
            return Cow::Borrowed(&buffer.text);
        }
        self.prefix_with_tail(&buffer.text[..length], canonical, end)
    }

    fn prefix_with_tail<'a>(&'a self, head: &'a str, canonical: usize, end: usize) -> Cow<'a, str> {
        if canonical == end {
            return Cow::Borrowed(head);
        }
        let mut text = String::with_capacity(head.len() + (end - canonical));
        text.push_str(head);
        self.full
            .visit(canonical..end, |chunk| text.push_str(chunk));
        Cow::Owned(text)
    }

    fn inference_prefix(&self, end: usize) -> Cow<'_, str> {
        if self
            .compacted
            .first()
            .is_none_or(|entry| end < entry.source.end)
        {
            return self.slice(0..end).expect("valid file prefix");
        }
        let next = self
            .compacted
            .partition_point(|entry| entry.source.end <= end);
        let canonical = self
            .compacted
            .get(next)
            .map_or(end, |entry| end.min(entry.source.start));
        let length = self.inference_boundary(canonical);
        self.prefix_with_tail(&self.inference()[..length], canonical, end)
    }

    fn preview_needs_join(&self, suffix: &str) -> bool {
        if self.has_compactions() {
            return self.projection.get().is_none();
        }
        match &self.full {
            SegmentStorage::Owned { .. } => false,
            SegmentStorage::Shared { text, end } => !text[*end..].starts_with(suffix),
            SegmentStorage::Files(files) => {
                files.joined.get().is_none()
                    && !files.spans.is_empty()
                    && files.preview_range(suffix).is_none()
            }
        }
    }

    fn raw_preview<'a>(&'a mut self, suffix: &'a str) -> SourceSegments<'a> {
        if !matches!(self.full, SegmentStorage::Shared { .. })
            && let Some(run) = self.prediction.0.upgrade()
            && let Some(storage) = run.preview_storage(self, suffix)
        {
            return SourceSegments {
                prefix: PreviewStorage::Prediction(storage),
                suffix,
                boundary: self.len(),
            };
        }
        self.full.preview(suffix)
    }

    fn inference_preview<'a>(&'a mut self, suffix: &'a str) -> SourceSegments<'a> {
        if !self.has_compactions() {
            return self.raw_preview(suffix);
        }
        SourceSegments {
            boundary: self.inference_len(),
            prefix: PreviewStorage::Projected {
                tape: self,
                retain: false,
            },
            suffix,
        }
    }
}

fn stage_suffix(text: &mut String, boundary: usize, suffix: &str) {
    if !text[boundary..].starts_with(suffix) {
        text.truncate(boundary);
        text.push_str(suffix);
    }
}

enum PreviewStorage<'a> {
    Local(&'a mut SegmentStorage),
    Mutable(&'a mut String),
    Projected {
        tape: &'a mut SourceTape,
        retain: bool,
    },
    Prediction(Arc<String>),
    Shared(&'a str),
    Borrowed(&'a str),
    Joined {
        text: String,
        prediction: bool,
    },
}

struct SourceSegments<'a> {
    prefix: PreviewStorage<'a>,
    suffix: &'a str,
    boundary: usize,
}

impl<'a> SourceSegments<'a> {
    const fn new(prefix: &'a mut String, suffix: &'a str) -> Self {
        let boundary = prefix.len();
        Self {
            prefix: PreviewStorage::Mutable(prefix),
            suffix,
            boundary,
        }
    }

    const fn len(&self) -> usize {
        self.boundary + self.suffix.len()
    }

    fn since(&mut self, start: usize) -> Option<&str> {
        if start >= self.boundary {
            return self.suffix.get(start - self.boundary..);
        }
        if let PreviewStorage::Shared(text) = self.prefix {
            let mut joined = String::with_capacity(self.len());
            joined.push_str(text);
            joined.push_str(self.suffix);
            self.prefix = PreviewStorage::Joined {
                text: joined,
                prediction: true,
            };
        }
        match &mut self.prefix {
            PreviewStorage::Prediction(text) => text.get(start..self.boundary + self.suffix.len()),
            PreviewStorage::Projected { tape, .. } => {
                tape.projected_text(self.suffix.len());
                let text = tape.projection.get_mut().expect("initialized projection");
                stage_suffix(text, self.boundary, self.suffix);
                text.get(start..self.boundary + self.suffix.len())
            }
            PreviewStorage::Local(storage) => {
                if let SegmentStorage::Files(files) = &mut **storage {
                    let text = std::mem::take(files.materialize(self.suffix.len()));
                    **storage = text.into();
                }
                let SegmentStorage::Owned { text, .. } = &mut **storage else {
                    unreachable!()
                };
                stage_suffix(text, self.boundary, self.suffix);
                text.get(start..self.boundary + self.suffix.len())
            }
            PreviewStorage::Mutable(text) => {
                if text.len() == self.boundary {
                    text.push_str(self.suffix);
                }
                text.get(start..)
            }
            PreviewStorage::Borrowed(text) => text.get(start..),
            PreviewStorage::Joined { text, .. } => text.get(start..),
            PreviewStorage::Shared(_) => unreachable!(),
        }
    }

    fn text(&mut self) -> &str {
        self.since(0).expect("start of source")
    }

    fn transaction_text(&mut self) -> &str {
        if let PreviewStorage::Projected { retain, .. } = &mut self.prefix {
            *retain = true;
        }
        if let PreviewStorage::Local(storage) = &self.prefix
            && let SegmentStorage::Files(files) = &**storage
            && files
                .spans
                .first()
                .is_some_and(|first| first.local_end < self.boundary.div_ceil(2))
        {
            let mut joined = String::with_capacity(self.len());
            files.visit(0..self.boundary, |fragment| joined.push_str(fragment));
            joined.push_str(self.suffix);
            self.prefix = PreviewStorage::Joined {
                text: joined,
                prediction: false,
            };
        }
        self.text()
    }

    fn into_joined(mut self, metrics: Option<&mut ProjectMetrics>) -> Option<String> {
        if let PreviewStorage::Joined { text, prediction } = &mut self.prefix {
            if *prediction && let Some(metrics) = metrics {
                metrics.prediction_copy_bytes += self.boundary;
            }
            Some(std::mem::take(text))
        } else {
            None
        }
    }
}

impl Drop for SourceSegments<'_> {
    fn drop(&mut self) {
        if let PreviewStorage::Projected {
            tape,
            retain: false,
        } = &mut self.prefix
            && let Some(text) = tape.projection.get_mut()
        {
            text.truncate(self.boundary);
        }
        if let PreviewStorage::Mutable(text) = &mut self.prefix {
            text.truncate(self.boundary);
        }
    }
}

#[derive(Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "Lazy child reads, image mode, member collection, and boundary reuse track independent graph state."
)]
struct InputGraph {
    characters: crate::source::character_reader::CharacterState,
    has_short_verbs: bool,
    verb_readers: Option<(usize, Vec<(String, bool)>)>,
    raw_prefix: Option<Box<ReadPrefix>>,
    // An executed inputenc load survives return from the included file.
    inputenc: Option<&'static str>,
    lazy_children: bool,
    replay: declared::Replay,
    figures: HashSet<PathBuf>,
    image_mode: bool,
    input_labels: HashMap<PathBuf, Option<String>>,
    decoded_hashes: BTreeMap<PathBuf, Option<[u8; 32]>>,
    all_members: bool,
    selected: HashSet<PathBuf>,
    trace: Option<Box<ProjectTrace>>,
    pending_cache: Option<(PathBuf, Arc<CompiledConfig>)>,
    cache: Option<ProjectCache>,
    cache_complete_graph: bool,
    checkpoint_exports: Option<(blake3::Hash, Arc<DeclarationSnapshot>)>,

    source: SourceTape,
    declaration_index: syntax::DeclarationIndex,

    raw_declarations: Option<Box<syntax::DeclarationIndex>>,
    raw_restart: Option<(SourceRevision, Arc<Config>)>,
    projected_exports: Option<Box<crate::source_model::ProjectExportIndex>>,
    protection_run: Option<Arc<ProtectionRun>>,
    export_index: crate::source_model::ProjectExportIndex,

    snapshots: SnapshotState,
    export_boundary_end: usize,
    timeline: DeclarationTimeline,
    // Literal binding targets, including definitions with unknown signatures.
    // Their calls may invalidate later dynamic names and must stay in history.
    binding_targets: HashSet<String>,
    dynamic_inputs: Option<Box<dynamic_inputs::DynamicInputs>>,

    files: HashMap<PathBuf, FileState>,
    preamble_end: Option<usize>,
    document_guard: DocumentGuard,
    revision: u64,
    last_options: Option<DeclarationMemo>,
    // This graph belongs to one immutable explicit base configuration. A
    // historical policy refusal can retain the conservative false answer;
    // incomplete source must keep checking when later inputs complete it.
    boundary_policy_refused: bool,
    metrics: Option<ProjectMetrics>,
}

#[derive(PartialEq, Eq, Hash)]
struct ProjectSemanticState {
    engine: EngineProfile,
    syntax: SyntaxConfig,
    protect: ProtectConfig,
}

impl ProjectSemanticState {
    fn compile(
        &self,
        base: &Arc<CompiledConfig>,
        view: Option<ImportView<'_>>,
    ) -> Result<Arc<CompiledConfig>, String> {
        let mut syntax = self.syntax.clone();
        if let Some(imports) = view {
            imports.apply(&mut syntax, &base.config.syntax);
        }
        if self.engine == base.config.project.engine
            && syntax == base.config.syntax
            && self.protect == base.config.protect
        {
            return Ok(Arc::clone(base));
        }
        let mut compiled = base
            .with_project_syntax(syntax, self.protect.clone())
            .map_err(|error| error.to_string())?;
        compiled.config.project.engine = self.engine;
        Ok(Arc::new(compiled))
    }
}

impl From<Config> for ProjectSemanticState {
    fn from(options: Config) -> Self {
        Self {
            engine: options.project.engine,
            syntax: options.syntax,
            protect: options.protect,
        }
    }
}

struct FileState {
    end: usize,
    options: OnceLock<Arc<ProjectSemanticState>>,
    imports: FileImports,
}

#[derive(Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
struct FileImports {
    document_end: Option<ProjectDocumentEnd>,
    short_verbs: Option<Vec<char>>,
    verb_reader_events: Vec<crate::config::VerbReaderEvent>,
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

#[derive(Clone, Copy)]
struct ImportView<'a> {
    file: &'a FileImports,
    versions: &'a DeclarationVersions,
}

impl FileImports {
    fn merge_character_entries(&mut self, source: &str, other: &[crate::config::VerbReaderEvent]) {
        use crate::config::VerbReaderEvent;
        let mut left = self
            .verb_reader_events
            .iter()
            .filter(|event| event.characters.is_some())
            .peekable();
        let mut right = other
            .iter()
            .filter(|event| event.characters.is_some())
            .peekable();
        if left.peek().is_none() && right.peek().is_none() {
            return;
        }
        let mut prior = CharacterState::default();
        let mut incoming = CharacterState::default();
        let mut previous_scopes = CharacterScopes::default();
        let mut incoming_scopes = CharacterScopes::default();
        let mut cursor = 0;
        let mut merged = Vec::new();
        while left.peek().is_some() || right.peek().is_some() {
            let at = left
                .peek()
                .map_or(usize::MAX, |event| event.at)
                .min(right.peek().map_or(usize::MAX, |event| event.at));
            if at > cursor {
                previous_scopes.advance(&mut prior, &source[cursor..at]);
                incoming_scopes.advance(&mut incoming, &source[cursor..at]);
                cursor = at;
            }
            let mut anchor = None;
            while let Some(event) = left.next_if(|event| event.at == at) {
                prior = event
                    .characters
                    .as_deref()
                    .expect("character event")
                    .clone();
                anchor.clone_from(&event.loader);
            }
            while let Some(event) = right.next_if(|event| event.at == at) {
                incoming = event
                    .characters
                    .as_deref()
                    .expect("character event")
                    .clone();
                anchor.clone_from(&event.loader);
            }
            let mut state = prior.clone();
            state.join(&incoming);
            merged.push(VerbReaderEvent {
                at,
                loader: anchor,
                characters: Some(Box::new(state)),
                active: None,
                short_verbs: None,
            });
        }
        for event in &mut self.verb_reader_events {
            event.characters = None;
        }
        self.verb_reader_events
            .retain(|event| event.active.is_some() || event.short_verbs.is_some());
        self.verb_reader_events.extend(merged);
        self.verb_reader_events.sort_by_key(|event| event.at);
    }

    fn valid_for(&self, versions: &DeclarationVersions) -> bool {
        let mut previous = self.entry;
        versions.contains(previous)
            && self.loaders.iter().all(|change| {
                let valid = previous <= change.before
                    && change.before < change.after
                    && versions.contains(change.after);
                previous = change.after;
                valid
            })
    }

    const fn view<'a>(&'a self, versions: &'a DeclarationVersions) -> ImportView<'a> {
        ImportView {
            file: self,
            versions,
        }
    }
}

impl ImportView<'_> {
    fn apply(self, syntax: &mut SyntaxConfig, base: &SyntaxConfig) {
        syntax.project_document_end = self.file.document_end;
        syntax
            .verb_reader_events
            .clone_from(&self.file.verb_reader_events);
        if let Some(active) = &self.file.short_verbs {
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
        self.versions
            .imports(0, self.file.entry)
            .apply(syntax, 0, None);
        self.versions.apply_loaders(self.file, syntax);
    }
}

#[derive(Default)]
struct SegmentLedger {
    raw: blake3::Hasher,
    projected: Option<Box<blake3::Hasher>>,
    boundaries: blake3::Hasher,
}

impl SegmentLedger {
    fn commit(&mut self, source: &str, compact: bool) {
        if compact && self.projected.is_none() {
            self.projected = Some(Box::new(self.raw.clone()));
        }
        self.raw.update(source.as_bytes());
        if let Some(projection) = &mut self.projected {
            projection.update(if compact { b"\n" } else { source.as_bytes() });
        }
    }

    fn inference(&self, raw: blake3::Hash) -> blake3::Hash {
        self.projected.as_ref().map_or(raw, |hash| hash.finalize())
    }

    fn preview(&self, suffix: &str) -> SourceRevision {
        let mut extended;
        let hash = if suffix.is_empty() {
            &self.raw
        } else {
            extended = self.raw.clone();
            extended.update(suffix.as_bytes());
            &extended
        };
        SourceRevision {
            end: usize::try_from(hash.count()).expect("source length fits memory"),
            digest: hash.finalize(),
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct InferredSyntax {
    engine: EngineProfile,
    syntax: SyntaxConfig,
    protect: ProtectConfig,
    aliases: std::collections::BTreeMap<String, crate::config::EnvironmentAlias>,
    arguments: std::collections::BTreeMap<String, crate::config::EnvironmentArguments>,
}

impl InferredSyntax {
    fn from_config(options: &Config) -> Self {
        Self::from_domains(options.project.engine, &options.syntax, &options.protect)
    }

    fn from_domains(engine: EngineProfile, syntax: &SyntaxConfig, protect: &ProtectConfig) -> Self {
        let mut syntax = syntax.clone();
        Self {
            engine,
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
            engine: self.engine,
            syntax: self.syntax,
            protect: self.protect,
        }
    }

    fn apply(self, base: &Config) -> Config {
        let state = self.into_semantics();
        let mut config = base.with_semantics(state.syntax, state.protect);
        config.project.engine = state.engine;
        config
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct DeclarationCheckpoint {
    options: InferredSyntax,
    reuse: DeclarationReuse,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(remote = "syntax::DeclarationReuseBoundary")]
enum StoredBoundary {
    Safe,
    Pending,
    PolicyRefused,
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
struct DeclarationReuse {
    #[serde(with = "StoredBoundary")]
    boundary: syntax::DeclarationReuseBoundary,
    independent_append_safe: bool,
    reader_settled: bool,
}

impl DeclarationReuse {
    fn can_publish(self) -> bool {
        self.reader_settled || self.boundary == syntax::DeclarationReuseBoundary::Safe
    }

    fn can_extend(self) -> bool {
        self.independent_append_safe || self.can_publish()
    }
}

struct DeclarationMemo {
    revision: u64,
    options: Arc<Config>,
    semantic: OnceLock<Arc<ProjectSemanticState>>,
    reuse: DeclarationReuse,
    compiled: Option<Arc<syntax::CompiledSyntax>>,
}

#[derive(Default)]
enum SnapshotState {
    #[default]
    Empty,
    Staged(usize, Arc<DeclarationSnapshot>),
    Exact(usize, Arc<DeclarationSnapshot>),
    Stable(Arc<DeclarationSnapshot>),
}

impl SnapshotState {
    const fn published(&self, end: usize) -> Option<&Arc<DeclarationSnapshot>> {
        match self {
            Self::Stable(snapshot) => Some(snapshot),
            Self::Exact(at, snapshot) if *at == end => Some(snapshot),
            _ => None,
        }
    }

    const fn at(&self, end: usize) -> Option<&Arc<DeclarationSnapshot>> {
        match self {
            Self::Staged(at, snapshot) if *at == end => Some(snapshot),
            _ => self.published(end),
        }
    }

    const fn stable(&self) -> Option<&Arc<DeclarationSnapshot>> {
        if let Self::Stable(snapshot) = self {
            Some(snapshot)
        } else {
            None
        }
    }

    fn stage(&mut self, end: usize, exports: Arc<DeclarationSnapshot>) {
        if self.published(end).is_none() {
            *self = Self::Staged(end, exports);
        }
    }

    fn advance(&mut self, preserve: bool) {
        if !preserve || self.stable().is_none() {
            *self = Self::Empty;
        }
    }
}

struct PreparedPrefix<'a> {
    segment: &'a str,
    joined: Option<String>,
    controls: Option<blocks::ControlTape<'a>>,
    base: u64,
    bindings: Option<blocks::BlockBindings>,
    options: Arc<Config>,
    commit: PrefixCommit,
    dynamic: Option<Box<dynamic_inputs::DynamicInputs>>,
}

enum PrefixCommit {
    Reuse,
    Recompute,
    Publish(Box<PrefixPublication>),
    Projected(Box<syntax::DeclarationIndex>),
    Raw(Box<PrefixPublication>),
}

struct PrefixPublication {
    reader: syntax::DeclarationIndex,
    exports: Option<DeclarationSnapshot>,
}

impl PreparedPrefix<'_> {
    const fn reusable(&self, revision: u64) -> bool {
        self.base == revision && matches!(self.commit, PrefixCommit::Reuse)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeclarationBoundary {
    Current,
    RootEnd,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InferenceSource {
    Original,
    Projected,
    RawRetry,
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

#[derive(Clone)]
struct Input {
    argument: Range<usize>,
    span: Range<usize>,
    read_through: usize,
}

impl Input {
    fn branch<'a>(&self, source: &'a str, exists: bool) -> Option<&'a str> {
        if self.argument.end == self.span.end {
            return None;
        }
        let start = trivia_end(source, self.argument.end);
        let first_end = syntax::balanced_end(source, start, b'{', b'}')?;
        let body = if exists {
            &source[start + 1..first_end - 1]
        } else {
            &source[trivia_end(source, first_end) + 1..self.span.end - 1]
        };
        (!body.is_empty()).then_some(body)
    }

    fn operand<'a>(&self, source: &'a str) -> &'a str {
        let argument = &source[self.argument.clone()];
        if argument.starts_with('{') {
            argument[1..argument.len() - 1].trim()
        } else {
            argument
        }
    }

    fn name<'a>(&self, source: &'a str, command: &str) -> Cow<'a, str> {
        let name = self.operand(source);
        let extension = match command {
            "standaloneconfig" => return Cow::Borrowed(""),
            "LoadLetterOption" => return Cow::Owned(format!("{name}.lco")),
            "documentclass" | "LoadClass" | "LoadClassWithOptions" => "cls",
            "usepackage" | "RequirePackage" | "RequirePackageWithOptions" => "sty",
            "LoadLetterOptions" => "lco",
            _ => return Cow::Borrowed(name),
        };
        let mut expanded = String::with_capacity(name.len() + extension.len() + 1);
        for part in name
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
        {
            if !expanded.is_empty() {
                expanded.push(',');
            }
            expanded.push_str(part);
            if extension == "lco"
                || Path::new(part)
                    .extension()
                    .is_none_or(|ext| ext != extension)
            {
                expanded.push('.');
                expanded.push_str(extension);
            }
        }
        Cow::Owned(expanded)
    }

    fn loader_command<'a>(&self, source: &'a str, syntax: &SyntaxConfig) -> Option<&'a str> {
        let (command, _) = syntax::command_at(source, self.span.start)?;
        if syntax.commands.contains_key(command) {
            return None;
        }
        let ignored = matches!(command, "input" | "include" | "InputIfFileExists")
            && self
                .operand(source)
                .split(',')
                .all(|name| ignored_input_extension(name, syntax));
        (!ignored).then_some(command)
    }

    fn leading_line<'a>(&self, source: &'a str, config: &Config) -> Option<&'a str> {
        let end = syntax::line_end(source, self.span.end);
        let (command, _) = syntax::command_at(source, self.span.start)?;
        if end == source.len()
            || self.read_through != self.span.end
            || !LoaderRun::supports_batch(config)
            || !config.syntax.commands.is_empty()
            || !config.syntax.environment_aliases.is_empty()
            || !config.syntax.inferred_environment_aliases.is_empty()
            || config.protect.commands.iter().any(|name| name == command)
            || !config.syntax.entry_short_verbs.is_empty()
            || !config.syntax.verb_reader_events.is_empty()
            || crate::source_model::SourceModel::has_anchored_loader_events(config)
            || !source[self.span.end..end].trim_ascii().is_empty()
            || source[..self.span.start].contains('\\')
            || source.contains("^^")
            || trivia_end(source, 0) != self.span.start
            || !source[self.span.start + 1..self.span.end]
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_./,={}[] \t".contains(&byte))
        {
            return None;
        }
        Some(&source[..end])
    }

    fn plain_file(&self, source: &str, command: &str) -> bool {
        let name = self.operand(source);
        if !matches!(command, "input" | "include")
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_./".contains(&byte))
        {
            return false;
        }
        let operand = source[self.span.start + 1 + command.len()..self.span.end].trim_start();
        operand
            .strip_prefix('{')
            .and_then(|value| value.strip_suffix('}'))
            == Some(name)
            || command == "input" && operand == name
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DocumentClass {
    Standalone,
    Other,
}

#[derive(Default)]
struct ParsedInputs {
    inherited: Vec<(usize, usize)>,
    document_class: Option<DocumentClass>,
    inputs: Vec<Input>,
    document_start: Option<usize>,
    protected_end: usize,
    carry: LoaderCarry,
}

impl ParsedInputs {
    fn contains(&self, input: &Input) -> bool {
        self.inputs
            .binary_search_by_key(&input.span.start, |item| item.span.start)
            .is_ok_and(|position| self.inputs[position].span.end == input.span.end)
    }

    fn inherited_at(&self, offset: usize) -> usize {
        self.inherited
            .binary_search_by_key(&offset, |&(start, _)| start)
            .map_or(0, |position| self.inherited[position].1)
    }
}

#[derive(Default)]
struct LoaderCarry {
    conditions: Vec<Option<bool>>,
    operand: bool,
    message: Option<syntax::MessageTail>,
}

impl LoaderCarry {
    fn resume(&self, source: &str, at: usize, message_end: Option<usize>) -> Option<usize> {
        message_end.or_else(|| {
            self.operand.then(|| {
                let start = trivia_end(source, at);
                syntax::command_at(source, start).map_or(start, |(_, end)| end)
            })
        })
    }
}

struct PendingLoader {
    branch: Option<Arc<ImportSource>>,
    forward_stop: bool,
    characters: crate::source::character_reader::CharacterState,
    children: std::vec::IntoIter<PathBuf>,
    before: Option<LoaderCheckpoint>,
    options: Arc<Config>,
}

struct LocalReaders {
    copies: bool,
    short_verbs: bool,
}

struct InputFrame {
    inline_branch: bool,
    character_scopes: Option<Box<crate::source::character_reader::CharacterScopes>>,
    verb_reader_events: Vec<crate::config::VerbReaderEvent>,
    local: LocalReaders,
    document_end: Option<ProjectDocumentEnd>,
    document_end_checked: usize,
    document_end_candidate_cursor: usize,
    document_end_index: Option<Arc<crate::layout::DocumentEndIndex>>,
    document_end_pending: Vec<(usize, usize)>,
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
    file_endinput: Option<FileStop>,
}

#[derive(Default)]
struct LoaderCursor {
    events: Option<LoaderEvents>,
    resumed: usize,
    fallback: usize,
    reads: usize,
    hashed: usize,
    visited: usize,
    lexed: usize,
    layout: usize,
    rewinds: usize,
    file: std::sync::Weak<String>,
    series: LiteralSeries,
}

#[derive(Default)]
struct LiteralSeries {
    hash: blake3::Hasher,
    index: crate::source_model::ProjectReadIndex,
}

impl LiteralSeries {
    fn read<Output>(
        &mut self,
        source: &str,
        config: &Config,
        compiled: Option<&syntax::CompiledSyntax>,
        inspect: impl FnOnce(&syntax::ReaderOutput) -> Output,
    ) -> Result<Output, crate::FormatError> {
        let previous = self.index.revision();
        let start = previous.map_or(0, |version| version.end);
        self.hash.update(&source.as_bytes()[start..]);
        let revision = SourceRevision {
            end: source.len(),
            digest: self.hash.finalize(),
        };
        self.index
            .read_literal(source, config, compiled, previous, revision)
            .map(|batch| inspect(batch.output))
    }
}

struct ReadPrefix {
    end: usize,
    settings: crate::source::dependencies::ReaderSettings,
    ranges: Arc<Vec<Range<usize>>>,
}

fn unchanged_ranges(
    end: usize,
    previous: &Arc<Vec<Range<usize>>>,
    current: &Arc<Vec<Range<usize>>>,
    extended: bool,
) -> bool {
    (Arc::ptr_eq(previous, current)
        || extended
        || current.get(..previous.len()) == Some(previous.as_slice()))
        && current
            .get(previous.len())
            .is_none_or(|range| range.start >= end)
}

struct LoaderEvents {
    prefix: ReadPrefix,
    walk: LoaderWalk,
    parsed: Arc<ParsedInputs>,
}

struct LoaderProof<'a> {
    source: &'a str,
    start: usize,
    skip: usize,
    raw: &'a [crate::lexical_index::SourceToken],
}

impl LoaderProof<'_> {
    fn filename_macro(name: &str, config: &Config) -> bool {
        !name.is_empty()
            && name.bytes().all(|byte| byte.is_ascii_alphabetic())
            && !syntax::context_builtin_command(name)
            && !syntax::project_export_reader(name)
            && !syntax::LoaderBranches::control(name, config)
            && !config.syntax.environment_aliases.contains_key(name)
            && !config
                .syntax
                .inferred_environment_aliases
                .contains_key(name)
            && !config.syntax.commands.contains_key(name)
    }

    fn literal_argument(argument: &str, config: &Config) -> bool {
        let Some(value) = argument
            .trim_start()
            .strip_prefix('{')
            .and_then(|text| text.strip_suffix('}'))
        else {
            return false;
        };
        value
            .chars()
            .all(|ch| ch.is_alphanumeric() || "-_. /,".contains(ch))
            || value
                .trim()
                .strip_prefix('\\')
                .is_some_and(|name| Self::filename_macro(name, config))
    }

    fn observe(&mut self, projected: &crate::lexical_index::SourceToken, config: &Config) -> bool {
        use crate::lexical_index::SourceTokenKind;
        let mut covered = self.start + projected.span.start;
        if projected.kind != SourceTokenKind::Opaque {
            return covered < self.skip || self.accept(projected, self.start, config);
        }
        let end = projected.span.end + self.start;
        self.raw = &self.raw[self.raw.partition_point(|token| token.span.end <= covered)..];
        while covered < end {
            let Some((token, remaining)) = self.raw.split_first() else {
                return false;
            };
            if token.span.start != covered || token.span.end > end {
                return false;
            }
            self.raw = remaining;
            if token.span.start >= self.skip && !self.accept(token, 0, config) {
                return false;
            }
            covered = token.span.end;
        }
        true
    }

    fn accept(
        &mut self,
        token: &crate::lexical_index::SourceToken,
        base: usize,
        config: &Config,
    ) -> bool {
        use crate::lexical_index::SourceTokenKind;
        let at = token.span.start + base;
        let text = self.source;
        let local = &text[base..];
        match token.kind {
            SourceTokenKind::Control => (),
            SourceTokenKind::Comment if token.span.end == local.len() => return false,
            SourceTokenKind::Text if local[token.span.clone()].contains(['^', '$']) => {
                return false;
            }
            _ => return true,
        }
        let Some((name, end)) = token.control(local) else {
            return false;
        };
        let end = end + base;
        if config.syntax.commands.contains_key(name)
            || config.syntax.environment_aliases.contains_key(name)
            || config
                .syntax
                .inferred_environment_aliases
                .contains_key(name)
        {
            return false;
        }
        self.skip = match name {
            "input" | "include" | "documentclass" | "usepackage" | "RequirePackage" => {
                let Some(input) = input_at(text, at) else {
                    return false;
                };
                if !Self::literal_argument(&text[end..input.span.end], config) {
                    return false;
                }
                input.span.end
            }
            "def" | "gdef" | "newcommand" | "renewcommand" => {
                let Some(event) = syntax::DeclarationEvent::read(text, at, name, end) else {
                    return false;
                };
                let declaration = event.declaration;
                if !Self::filename_macro(event.name, config)
                    || event.arguments != Some(0)
                    || event.optional
                    || !declaration.signature.as_ref().is_some_and(|args| {
                        args.arguments == 0
                            && !args.optional_arguments
                            && args.signature.as_deref().is_none_or(str::is_empty)
                    })
                    || !text[declaration.body]
                        .chars()
                        .all(|ch| ch.is_alphanumeric() || "-_. /".contains(ch))
                    || text[declaration.span.clone()].contains(['%', '#', '[', ']'])
                {
                    return false;
                }
                declaration.span.end
            }
            "begin" | "end" => {
                let Some(("document", _, finish)) = syntax::env_after_command(text, name, end)
                else {
                    return false;
                };
                finish
            }
            "iftrue" | "iffalse" | "else" | "fi" | "begingroup" | "endgroup" | "bgroup"
            | "egroup" | "relax" => end,
            _ => return false,
        };
        true
    }
}

struct FileCut {
    ranges: Arc<Vec<Range<usize>>>,
    endinput: Option<usize>,
}

impl LoaderCursor {
    fn read(
        &mut self,
        text: &Arc<String>,
        end: usize,
        config: &Config,
        compiled: Option<&syntax::CompiledSyntax>,
    ) -> Result<FileCut, crate::FormatError> {
        let previous = self.series.index.revision();
        if self.file.as_ptr() != Arc::as_ptr(text) || previous.is_some_and(|old| old.end > end) {
            self.rewinds += usize::from(previous.is_some());
            self.file = Arc::downgrade(text);
            self.events = None;
            self.series = LiteralSeries::default();
        }
        let start = self.series.index.revision().map_or(0, |old| old.end);
        self.reads += 1;
        self.hashed += end - start;
        let before = self.series.index.protection_work().visited;
        let ranges = self
            .series
            .read(&text[..end], config, compiled, |output| FileCut {
                ranges: Arc::clone(&output.ranges),
                endinput: output.endinput,
            })
            .inspect_err(|_| self.events = None);
        self.visited += self.series.index.protection_work().visited - before;
        self.lexed += self.series.index.last_lexed_bytes();
        ranges
    }

    #[expect(
        clippy::too_many_lines,
        reason = "A loader transaction reuses or discards the prior prefix, walk and parsed events together."
    )]
    fn parse(
        &mut self,
        source: &str,
        options: &Config,
        compiled: &syntax::CompiledSyntax,
        ranges: &Arc<Vec<Range<usize>>>,
        returned: Option<(usize, &LoaderCarry, Option<usize>)>,
    ) -> Option<Arc<ParsedInputs>> {
        let end = source.len();
        let batch = self
            .series
            .index
            .revision()
            .filter(|version| version.end == end)
            .filter(|_| {
                self.file.upgrade().is_some_and(|file| {
                    file.as_str().as_ptr() == source.as_ptr() || file.starts_with(source)
                })
            })
            .and_then(|revision| self.series.index.literal_batch(source, revision, options))
            .filter(|batch| Arc::ptr_eq(&batch.output.ranges, ranges));
        let prior = self.events.take().filter(|saved| {
            let prefix = &saved.prefix;
            batch.is_some()
                && prefix.end <= end
                && returned.is_none_or(|(at, _, _)| at >= prefix.end)
                && prefix.settings.matches(options)
                && (unchanged_ranges(
                    prefix.end,
                    &prefix.ranges,
                    ranges,
                    self.series
                        .index
                        .extends_protection(prefix.end, &prefix.ranges, ranges),
                ) || saved.walk.newly_masked_tail(source, prefix, ranges))
        });
        let start = prior.as_ref().map_or(0, |entry| entry.prefix.end);
        if start == end
            && returned.is_none()
            && let Some(saved) = &prior
        {
            let output = Arc::clone(&saved.parsed);
            self.events = prior;
            return Some(output);
        }
        let cold = || {
            let tokens = batch.as_ref().map(|batch| batch.tokens());
            parse_loader_tokens(
                source,
                options,
                compiled,
                (ranges, tokens.as_deref()),
                returned,
            )
            .ok()
            .map(Arc::new)
        };
        let raw = batch.as_ref().and_then(|batch| batch.raw_since(start));
        let Some(raw) = raw.filter(|_| {
            LoaderRun::supports_batch(options)
                && !crate::source_model::SourceModel::has_anchored_loader_events(options)
                && prior
                    .as_ref()
                    .is_none_or(|saved| Arc::strong_count(&saved.parsed) == 1)
        }) else {
            self.fallback += 1;
            self.layout += end;
            self.events = prior;
            return cold();
        };
        let proof = LoaderProof {
            source,
            start,
            skip: start,
            raw,
        };
        let tokens = batch.as_ref().map(|batch| batch.tokens_since(start));
        let mut state = prior.unwrap_or_else(|| LoaderEvents {
            prefix: ReadPrefix {
                end: 0,
                settings: options.into(),
                ranges: Arc::clone(ranges),
            },
            walk: LoaderWalk::default(),
            parsed: Arc::default(),
        });
        let parsed = Arc::get_mut(&mut state.parsed).expect("exclusive loader transaction");
        self.layout += end - start;
        let result = state.walk.advance(
            source,
            start,
            (options, compiled, Some(proof)),
            (ranges, tokens.as_deref()),
            returned,
            parsed,
        );
        if !matches!(result, Ok(true)) {
            self.fallback += 1;
            if start != 0 {
                self.layout += end;
                return cold();
            }
            result.ok()?;
            parsed.carry.conditions = state.walk.conditions.finish();
            return Some(state.parsed);
        }
        self.resumed += usize::from(start > 0);
        state
            .walk
            .conditions
            .copy_stack(&mut parsed.carry.conditions);
        if returned.is_some()
            || !source.trim_end().ends_with('}')
            || parsed.carry.message.is_some()
            || parsed.carry.operand
        {
            return Some(state.parsed);
        }
        state.prefix.end = end;
        state.prefix.ranges = Arc::clone(ranges);
        let result = Arc::clone(&state.parsed);
        self.events = Some(state);
        Some(result)
    }
}

struct LoaderBindings(u8);

impl LoaderBindings {
    const NAMES: [&'static str; 4] = ["input", "include", "documentclass", "begin"];

    fn collect(file: &ImportSource, end: usize) -> Option<Self> {
        let source = file
            .text
            .get(..file.candidates.get(end.checked_sub(1)?)?.span.end)?;
        let mut names = 0;
        let mut rest = source.trim_ascii_start();
        while !rest.is_empty() {
            let (name, after) = syntax::command_at(rest, 0)?;
            let slot = Self::NAMES.iter().position(|&key| key == name)?;
            let group = rest[after..].trim_ascii_start();
            let finish = syntax::balanced_end(group, 0, b'{', b'}')?;
            let value = &group[1..finish - 1];
            if value.is_empty()
                || !value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_./".contains(&byte))
                || name == "begin" && value != "document"
            {
                return None;
            }
            names |= 1 << slot;
            rest = group[finish..].trim_ascii_start();
        }
        Some(Self(names))
    }

    fn accepts(&self, previous: &Config, current: &Config) -> bool {
        crate::source::dependencies::ReaderSettings::same_loader_context(previous, current)
            && Self::NAMES.iter().enumerate().all(|(slot, &name)| {
                self.0 & (1 << slot) == 0
                    || !previous.syntax.commands.contains_key(name)
                        && !current.syntax.commands.contains_key(name)
            })
    }
}

#[derive(Default)]
struct LoaderRun {
    local: std::cell::RefCell<Option<Box<LoaderCursor>>>,
    owner: std::sync::Weak<String>,
    bindings: OnceLock<Option<LoaderBindings>>,
    active_depth: usize,
    options: Option<Arc<Config>>,
    child_start: Option<usize>,
    end: usize,
    verified: bool,
    document_start: Option<usize>,
    ahead: bool,
}

impl LoaderRun {
    fn parse_ranges(
        &self,
        source: &str,
        options: &Config,
        compiled: &syntax::CompiledSyntax,
        ranges: &Arc<Vec<Range<usize>>>,
        returned: Option<(usize, &LoaderCarry, Option<usize>)>,
    ) -> Option<Arc<ParsedInputs>> {
        self.local
            .borrow_mut()
            .get_or_insert_default()
            .parse(source, options, compiled, ranges, returned)
    }

    fn record_work(&self, metrics: &mut ProjectMetrics) {
        if let Some(local) = self.local.borrow().as_ref() {
            metrics.local_reads += local.reads;
            metrics.local_hashed += local.hashed;
            metrics.local_visited += local.visited;
            metrics.local_lexed += local.lexed;
            metrics.local_layout += local.layout;
            metrics.local_resumed += local.resumed;
            metrics.local_fallback += local.fallback;
            metrics.local_rewinds += local.rewinds;
        }
    }

    fn local_ranges(
        &self,
        file: &ImportSource,
        end: usize,
        config: &Config,
        compiled: &syntax::CompiledSyntax,
    ) -> Result<Arc<Vec<Range<usize>>>, crate::FormatError> {
        self.local
            .borrow_mut()
            .get_or_insert_default()
            .read(&file.text, end, config, Some(compiled))
            .map(|cut| cut.ranges)
    }

    fn parse_local(
        &self,
        file: &ImportSource,
        end: usize,
        config: &Config,
        compiled: &syntax::CompiledSyntax,
    ) -> Option<Arc<ParsedInputs>> {
        let options = macro_protected_config(config);
        let ranges = self.local_ranges(file, end, &options, compiled).ok()?;
        self.parse_ranges(&file.text[..end], &options, compiled, &ranges, None)
    }

    fn returned_reader(
        &self,
        graph: &InputGraph,
        config: &Config,
        compiled: &syntax::CompiledSyntax,
    ) -> Option<LoaderCarry> {
        let start = self.child_start?;
        let local_source = graph.source.slice(start..graph.source.len())?;
        let child = local_source.as_ref();
        let pending = || {
            let mut rest = child.as_bytes();
            while let Some(offset) = memchr::memrchr(b'\\', rest) {
                if syntax::command_at(child, offset).is_some_and(|(name, end)| {
                    syntax::reads_single_token(name) && trivia_end(child, end) == child.len()
                }) {
                    return true;
                }
                let Some(at) = memchr::memrchr2(b'%', b'\n', &rest[..offset]) else {
                    break;
                };
                if rest[at] != b'%' {
                    break;
                }
                rest = &rest[..at];
            }
            false
        };
        let continued_reader = || {
            let conditions = self.active_depth != 0
                || !config.syntax.conditions.is_empty()
                || child.contains("if");
            memchr::memchr_iter(b'\\', child.as_bytes()).any(|offset| {
                if !conditions
                    && !matches!(
                        child.as_bytes().get(offset + 1),
                        Some(b't' | b'w' | b'P' | b'C' | b'G' | b'm')
                    )
                {
                    return false;
                }
                syntax::command_at(child, offset).is_some_and(|(name, end)| {
                    conditions && syntax::LoaderBranches::control(name, config)
                        || syntax::MessageTail::pending(child, name, end).is_some()
                })
            })
        };
        let incoming = LoaderCarry {
            conditions: vec![Some(true); self.active_depth],
            ..LoaderCarry::default()
        };
        if !pending() && !continued_reader() {
            return (self.active_depth != 0).then_some(incoming);
        }
        if self.active_depth == 0
            && child.contains(r"\if")
            && crate::source::character_reader::CharacterScopes::has_assignment(child)
            && crate::source::character_reader::CharacterState::default().observe_setup(child)
        {
            return None;
        }
        let returned = (self.active_depth != 0).then_some((0, &incoming, None));
        let options = macro_protected_config(config);
        let committed = graph
            .source
            .exact_protection(&graph.declaration_index, &options);
        let parsed = committed
            .as_deref()
            .map(Vec::as_slice)
            .or_else(|| {
                let published = graph.declaration_index.published_revision()?;
                let suffix = graph.source.slice(published.end..graph.source.len())?;
                if !suffix.bytes().all(|byte| byte.is_ascii_whitespace()) {
                    return None;
                }
                graph
                    .declaration_index
                    .protected_prefix(&graph.source, &options)
            })
            .map_or_else(
                || read_loader_segment(child, &options, compiled, returned),
                |ranges| {
                    let selected = &ranges[ranges.partition_point(|range| range.end <= start)..];
                    let local: Vec<_> = selected
                        .iter()
                        .map(|range| range.start.saturating_sub(start)..range.end - start)
                        .collect();
                    literal_inputs_from_ranges(child, &options, compiled, &local, returned)
                },
            )
            .ok()?;
        let carry = parsed.carry;
        (!carry.conditions.is_empty() || carry.operand || carry.message.is_some()).then_some(carry)
    }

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

    fn same_options(&self, file: &ImportSource, options: &Arc<Config>) -> bool {
        self.owner.as_ptr() == Arc::as_ptr(&file.text)
            && self.options.as_ref().is_some_and(|prior| {
                Arc::ptr_eq(prior, options)
                    || self.verified
                        && self
                            .bindings
                            .get_or_init(|| LoaderBindings::collect(file, self.end))
                            .as_ref()
                            .is_some_and(|reads| reads.accepts(prior, options))
            })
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
            || self.owner.as_ptr() != Arc::as_ptr(&file.text)
            || memo.revision != graph.revision
            || self.same_options(file, &memo.options)
            || graph.current_declaration_snapshot().is_some()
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
        let end = file.candidates[self.end - 1].span.end;
        let loaders = &mut *self;
        let settings = &options;
        let (snapshot, verified) = rayon::join(
            || graph.declaration_snapshot(config),
            move || {
                Self::verify(
                    candidates,
                    loaders
                        .parse_local(file, end, settings, &compiled)?
                        .as_ref(),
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
        let cached = index < self.end && self.same_options(file, options);
        let parse = |run: &Self, end| {
            if file.candidates.len() > 1
                && let Some(compiled) = graph
                    .last_options
                    .as_ref()
                    .and_then(|memo| memo.compiled.as_ref())
            {
                run.parse_local(file, end, options, compiled)
            } else {
                graph.literal_inputs(&source[..end]).ok().map(Arc::new)
            }
        };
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
            if self.end != end || self.owner.as_ptr() != Arc::as_ptr(&file.text) {
                self.end = end;
                self.owner = Arc::downgrade(&file.text);
                self.bindings.take();
            }
            self.options = Some(Arc::clone(options));
            self.verified = false;
            if end > index + 1
                && Self::supports_batch(options)
                && let Some(parsed) = parse(self, cursor)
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
        let parsed = parse(self, input.span.end)?;
        parsed.contains(input).then_some(parsed.document_start)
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
use declaration_versions::{
    DeclarationTimeline, DeclarationVersions, DeclarationView, LoaderCheckpoint,
};

impl InputGraph {
    fn needs_preamble(&self, root: &Path) -> bool {
        self.all_members
            || self.cache.is_some()
            || self.pending_cache.is_some()
            || self.selected.is_empty()
            || self
                .selected
                .iter()
                .any(|path| path != root && !self.files.contains_key(path))
    }

    fn freeze(mut self, root: &Path, fingerprint: Option<blake3::Hash>) -> PreparedGraph {
        self.source.ledger = None;
        self.source.offered = None;
        let mut readers =
            PendingReaders::for_selection(self.all_members, &self.selected, &self.files);
        if let Some(mut text) = self.source.projection.take()
            && let Ok(state) = readers.get_mut()
            && state.remaining != Some(0)
        {
            let furthest = self
                .files
                .iter()
                .filter(|(path, file)| {
                    file.options.get().is_none()
                        && (self.all_members || self.selected.contains(*path))
                })
                .map(|(_, file)| file.end)
                .max()
                .unwrap_or(0);
            let next = self
                .source
                .compacted
                .partition_point(|entry| entry.source.end <= furthest);
            if next > 0 {
                let end = self
                    .source
                    .compacted
                    .get(next)
                    .map_or(furthest, |entry| furthest.min(entry.source.start));
                text.truncate(self.source.inference_boundary(end));
                if text.capacity() > text.len().saturating_mul(2).max(64 * 1024) {
                    text.shrink_to_fit();
                }
                state.cursor.get_or_insert_default().prefix = PrefixBuffer { end, text };
            }
        }
        PreparedGraph {
            readers,
            preamble_readers: OnceLock::new(),
            root: root.to_owned(),
            figures: self.figures,
            input_labels: self.input_labels,
            source: self.source,
            files: self.files,
            versions: self.timeline.versions,
            preamble_end: self.preamble_end,
            fingerprint,
            cache_status: "disabled",
        }
    }

    fn schedule_replay(&self) -> bool {
        if self.lazy_children {
            self.replay.needs_scan()
        } else {
            !self
                .cache
                .as_ref()
                .is_some_and(ProjectCache::has_saved_entries)
        }
    }

    fn observe_inputenc(&mut self, preamble: &str) {
        if let Some(label) = super::source_encoding::inputenc_at_loader(preamble) {
            self.inputenc = Some(label);
        }
    }

    fn open_cache(&mut self) {
        if let Some((root, base)) = self.pending_cache.take() {
            self.cache = ProjectCache::open(&root, &base.config);
        }
    }

    fn checkpoint(
        &mut self,
        kind: u8,
        suffix: &str,
        digest: Option<blake3::Hash>,
    ) -> Option<String> {
        if self.source.len() < LARGE_PROJECT_PREFIX {
            return None;
        }
        self.open_cache();
        let cache = self.cache.as_mut()?;
        let revisions = self.source.revisions();
        let full = revisions.raw.finalize();
        if kind == 0 {
            return Some(self.checkpoint_exports.as_ref().map_or_else(
                || cache.key(kind, &[full]),
                |(parent, _)| cache.key(kind, &[*parent, full]),
            ));
        }
        let inferred = revisions.inference(full);
        Some(cache.key(
            kind,
            &[
                full,
                inferred,
                revisions.boundaries.finalize(),
                digest.unwrap_or_else(|| blake3::hash(suffix.as_bytes())),
            ],
        ))
    }

    fn current_revision(&mut self) -> SourceRevision {
        self.source
            .trusted_raw(&self.export_index)
            .filter(|revision| revision.end == self.source.len())
            .unwrap_or_else(|| self.source.revisions().preview(""))
    }

    fn execute_declaration_snapshot(&mut self, config: &Config) -> Arc<DeclarationSnapshot> {
        let started = self.metrics.as_ref().map(|_| Instant::now());
        let revision = self.current_revision();
        let previous = self.source.trusted_raw(&self.export_index);
        let committed = self
            .declaration_index
            .protected_revision(revision, config)
            .or_else(|| self.export_index.settled_protection(revision, config))
            .or_else(|| {
                self.source
                    .whitespace_protection(&self.declaration_index, config)
            });
        let ranges = committed.as_deref().map(Vec::as_slice);
        let compacted = self.source.has_compactions();
        let before = self.export_index.protection_work().visited;
        let reader = if compacted && ranges.is_none() {
            self.raw_declarations.get_or_insert_default().as_mut()
        } else {
            &mut self.declaration_index
        };
        if ranges.is_none() {
            reader.offer_prefix(if compacted {
                previous
            } else {
                self.source.trusted_inference(reader)
            });
        }
        let (exports, options) = reader.execute_snapshot(
            &self.source,
            config,
            &mut self.export_index,
            (previous, revision),
            ranges,
        );
        self.source.raw_receipt = Some(revision.digest);
        if compacted && self.replay.blocked() && ranges.is_none() {
            self.raw_restart = options.map(|options| (revision, Arc::new(options)));
        }
        if !compacted && ranges.is_none() {
            self.source.inference_receipt = reader.published_revision().map(|saved| saved.digest);
        }

        if let (Some(metrics), Some(started)) = (&mut self.metrics, started) {
            let elapsed = started.elapsed();
            let projected = self.export_index.last_export_elapsed;
            if ranges.is_none() {
                Self::record_declaration_work(
                    metrics,
                    reader,
                    self.source.len(),
                    elapsed.saturating_sub(projected),
                );
                metrics.reader_batches += 1;
                metrics.export_protection_input_bytes += self.source.len();
                metrics.reader_visited += self
                    .export_index
                    .protection_work()
                    .visited
                    .saturating_sub(before);
                metrics.reader_failures += usize::from(
                    self.export_index.replay_work().0
                        == crate::source_model::ExportDecision::ProtectionError,
                );
                if compacted {
                    metrics.reader_compacted_input += self.source.len();
                } else if reader.published_revision() == Some(revision) {
                    metrics.reader_offers += 1;
                }
            }
            metrics.record_export_index(&self.export_index, self.source.len());
            eprintln!(
                "trace: project-export: end={}, raw-read={}, semantic-start={}, protection={}, elapsed={:.3} ms",
                self.source.len(),
                self.export_index.last_lexed_bytes(),
                self.export_index.last_semantic_start(),
                if ranges.is_some() { "shared" } else { "joint" },
                projected.as_secs_f64() * 1000.0
            );
        }
        Arc::new(exports)
    }

    fn accept_prediction(
        &mut self,
        config: &Config,
    ) -> Option<Arc<protection_run::PredictionState>> {
        let state = self.protection_run.as_ref()?.infer_at(
            &self.source,
            config,
            &self.declaration_index,
            &mut self.export_index,
        )?;
        let revision = state.reader.published_revision()?;
        let ranges = state.reader.protected_revision(revision, config)?;
        if self
            .snapshots
            .at(self.source.len())
            .is_some_and(|exports| Arc::ptr_eq(exports, &state.exports))
            && (self.source.has_compactions()
                || self
                    .source
                    .exact_protection(&self.declaration_index, config)
                    .is_some_and(|published| Arc::ptr_eq(&published, &ranges)))
        {
            return Some(state);
        }
        if self.export_index.input.revision() == Some(revision) {
            self.source.raw_receipt = Some(revision.digest);
        }
        if self.source.has_compactions() {
            self.raw_declarations = Some(Box::new(state.reader.clone()));
            if self.replay.blocked() && state.boundary == syntax::DeclarationReuseBoundary::Safe {
                self.raw_restart = Some((revision, Arc::clone(&state.options)));
            }
        } else {
            self.declaration_index = state.reader.clone();
            self.source.inference_receipt = Some(revision.digest);
        }
        self.snapshots
            .stage(self.source.len(), Arc::clone(&state.exports));
        if let Some(metrics) = &mut self.metrics {
            metrics.export_ahead_hits += 1;
        }
        Some(state)
    }

    fn current_declaration_snapshot(&self) -> Option<&Arc<DeclarationSnapshot>> {
        self.snapshots.published(self.source.len())
    }

    fn declaration_snapshot(&mut self, config: &Config) -> Arc<DeclarationSnapshot> {
        if let Some(snapshot) = self.current_declaration_snapshot() {
            return Arc::clone(snapshot);
        }
        let key = if self.cache_complete_graph {
            None
        } else {
            self.checkpoint(0, "", None)
        };
        let (snapshot, boundary) = if let Some(cached) = key
            .as_ref()
            .and_then(|key| self.restore_export_checkpoint(key))
        {
            cached
        } else {
            let exports = self
                .snapshots
                .at(self.source.len())
                .cloned()
                .or_else(|| {
                    self.accept_prediction(config)
                        .map(|state| Arc::clone(&state.exports))
                })
                .unwrap_or_else(|| self.execute_declaration_snapshot(config));
            let boundary = self.export_boundary();
            if let Some(key) = &key {
                self.save_export_checkpoint(key, &exports, boundary);
            }
            (exports, boundary)
        };
        if let Some(key) = key {
            self.checkpoint_exports = Some((blake3::hash(key.as_bytes()), Arc::clone(&snapshot)));
        }
        self.snapshots = if boundary {
            if self.source.ends_with('\n') {
                self.export_boundary_end = self.source.len();
            }
            SnapshotState::Stable(Arc::clone(&snapshot))
        } else {
            SnapshotState::Exact(self.source.len(), Arc::clone(&snapshot))
        };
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
        prefix: &mut PreparedPrefix<'_>,
        base: &Config,
    ) -> Option<String> {
        if prefix.base != self.revision {
            return None;
        }
        let pending = &mut prefix.dynamic;
        let inputs = pending.get_or_insert_with(|| {
            self.dynamic_inputs
                .take()
                .unwrap_or_else(|| dynamic_inputs::DynamicInputs::seeded(self))
        });
        let version = match &prefix.commit {
            PrefixCommit::Publish(publication) | PrefixCommit::Raw(publication) => {
                publication.reader.published_revision()
            }
            _ => None,
        };
        let revision = version
            .filter(|version| version.end == self.source.len() + prefix.segment.len())
            .unwrap_or_else(|| self.source.revisions().preview(prefix.segment));
        inputs.track_reads = self.replay.recording();
        if let Some(text) = &prefix.joined {
            return inputs.expand(
                text,
                revision,
                expression,
                base,
                &prefix.options,
                self.metrics.as_mut(),
            );
        }
        let mut preview = self.source.raw_preview(prefix.segment);
        let result = inputs.expand(
            preview.transaction_text(),
            revision,
            expression,
            base,
            &prefix.options,
            self.metrics.as_mut(),
        );
        prefix.joined = preview.into_joined(self.metrics.as_mut());
        result
    }

    fn publish_segment(&mut self, source: &str, compact: bool) {
        self.raw_restart = None;
        if !source.is_empty() {
            self.snapshots.advance(true);
        }
        let shared_before = match &self.source.full {
            _ if matches!(self.source.offered, Some(SegmentOffer::Joined(_))) => 0,
            SegmentStorage::Shared { end, .. } => *end,
            _ => 0,
        };
        self.has_short_verbs |= mentions_short_verbs(source);
        if self.verb_readers.is_none() && may_copy_verb(source) {
            self.verb_readers = Some((0, Vec::new()));
        }
        if compact {
            if !self.source.has_compactions()
                && self
                    .source
                    .trusted_inference(&self.declaration_index)
                    .is_some()
            {
                self.raw_declarations = Some(Box::new(self.declaration_index.clone()));
            }
            self.source.append_compacted(source);
        } else {
            self.source.append(source);
        }
        if !source.is_empty()
            && let Some(revision) = self.export_index.input.revision()
            && revision.end == self.source.len()
            && let Some(ledger) = &self.source.ledger
            && ledger.raw.finalize() == revision.digest
        {
            self.source.raw_receipt = Some(revision.digest);
        }
        if let Some(run) = &self.protection_run {
            run.advance(&mut self.source);
        }
        if let Some(metrics) = &mut self.metrics {
            metrics.append_calls += 1;
            metrics.appended_bytes += source.len();
            let capacity = self.source.full.capacity()
                + self.source.projection.get().map_or(0, String::capacity);
            metrics.peak_tape_capacity = metrics.peak_tape_capacity.max(capacity);
            if matches!(self.source.full, SegmentStorage::Shared { .. }) {
                metrics.prediction_shared_bytes += source.len();
            } else {
                metrics.prediction_copy_bytes += shared_before;
            }
        }
        self.revision = self.revision.wrapping_add(1);
    }

    fn literal_ranges(
        &mut self,
        config: &Config,
        boundary: bool,
    ) -> Option<Arc<Vec<Range<usize>>>> {
        let revision = self.current_revision();
        let previous = self.source.trusted_raw(&self.export_index);
        let before = self.export_index.protection_work().visited;
        let result = self
            .export_index
            .input
            .read_literal(&self.source, config, None, previous, revision)
            .map(|batch| Arc::clone(&batch.output.ranges));
        self.source.raw_receipt = result.as_ref().ok().map(|_| revision.digest);
        if let Some(metrics) = &mut self.metrics {
            let visited = self.export_index.protection_work().visited - before;
            if boundary {
                metrics.raw_boundary_requests += 1;
                metrics.raw_boundary_visited += visited;
            } else {
                metrics.inherited_requests += 1;
                metrics.inherited_visited += visited;
            }
        }
        let Ok(ranges) = result else {
            self.raw_prefix = None;
            return None;
        };
        Some(ranges)
    }

    fn inherited_readers(&mut self, config: &Config) -> Option<&syntax::VerbState> {
        let options = macro_protected_config(config);
        self.literal_ranges(&options, false)?;
        self.export_index
            .literal_state(self.source.trusted_raw(&self.export_index)?, &options)
    }

    fn raw_boundary(&mut self, config: &Config) -> syntax::DeclarationReuseBoundary {
        if !syntax::declaration_reuse_config_supported(config) {
            return syntax::DeclarationReuseBoundary::Pending;
        }
        let Some(ranges) = self.literal_ranges(config, true) else {
            return syntax::DeclarationReuseBoundary::Pending;
        };
        let prior = self
            .raw_prefix
            .take()
            .filter(|saved| saved.settings.matches(config));
        let start = prior
            .as_ref()
            .filter(|saved| {
                saved.end <= self.source.len()
                    && unchanged_ranges(
                        saved.end,
                        &saved.ranges,
                        &ranges,
                        self.export_index.input.extends_protection(
                            saved.end,
                            &saved.ranges,
                            &ranges,
                        ),
                    )
            })
            .map_or(0, |saved| saved.end);
        if let Some(metrics) = &mut self.metrics {
            metrics.raw_boundary_input += self.source.len() - start;
        }
        let (status, resumable) =
            syntax::declaration_reuse_boundary_from(&self.source, config, &ranges, start);
        if resumable {
            self.raw_prefix = Some(Box::new(ReadPrefix {
                end: self.source.len(),
                settings: prior.map_or_else(|| config.into(), |saved| saved.settings),
                ranges,
            }));
        }
        status
    }

    fn active_verb_readers(&mut self, config: &Config) -> Option<&[(String, bool)]> {
        self.remember_verb_readers(config);
        if self.verb_readers.as_ref()?.0 != self.source.len() {
            let active = self.inherited_readers(config)?.verbs.clone();
            self.verb_readers = Some((self.source.len(), active));
        }
        Some(&self.verb_readers.as_ref()?.1)
    }

    fn active_short_verbs(&mut self, config: &Config) -> Option<Vec<char>> {
        if !self.has_short_verbs {
            return None;
        }
        self.export_index
            .verb_state(
                &self.source,
                &macro_protected_config(config),
                self.source.trusted_raw(&self.export_index),
            )
            .map(|state| state.short_verbs.clone())
            .or_else(|| Some(self.inherited_readers(config)?.short_verbs.clone()))
    }

    fn remember_verb_readers(&mut self, config: &Config) {
        let Some((end, active)) = &mut self.verb_readers else {
            return;
        };
        if *end != self.source.len()
            && let Some(readers) = self.export_index.verb_state(
                &self.source,
                &macro_protected_config(config),
                self.source.trusted_raw(&self.export_index),
            )
        {
            active.clone_from(&readers.verbs);
            *end = self.source.len();
        }
    }

    fn record_declaration_work(
        metrics: &mut ProjectMetrics,
        reader: &syntax::DeclarationIndex,
        input_bytes: usize,
        elapsed: Duration,
    ) {
        let (scan_bytes, incremental) = reader.scan_work();
        let protection_scan_bytes = reader.protection_scan_bytes();
        metrics.declaration_calls += 1;
        metrics.replay.declaration(reader);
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

    fn export_boundary(&self) -> bool {
        self.source
            .slice(self.export_boundary_end..self.source.len())
            .is_some_and(|suffix| syntax::project_export_boundary(&suffix))
    }

    fn plan_line<'a>(&mut self, source: &'a str) -> blocks::SegmentPlan<'a> {
        if source.len() >= 256
            && !self.source.has_compactions()
            && self
                .protection_run
                .as_ref()
                .is_some_and(|run| run.plans_line(&self.source, source))
        {
            return blocks::SegmentPlan::default();
        }
        self.plan_segment(source)
    }

    fn append_line(&mut self, source: &str) {
        let plan = self.plan_line(source);
        self.commit_line(source, plan);
    }

    fn commit_line(&mut self, source: &str, plan: blocks::SegmentPlan<'_>) {
        let reusable = plan.retain_options;
        if reusable
            && source.is_empty()
            && let SnapshotState::Staged(end, exports) = &self.snapshots
            && *end == self.source.len()
            && self.export_boundary()
        {
            self.snapshots = SnapshotState::Stable(Arc::clone(exports));
            if self.source.ends_with('\n') {
                self.export_boundary_end = self.source.len();
            }
        }
        let previous = self.source.len();
        let previous_newline = self.source.ends_with('\n');
        self.append_block(source, reusable, plan.bindings);
        self.publish_segment("\n", false);
        if reusable {
            if source.is_empty()
                && previous_newline
                && let Some((end, _)) = &mut self.verb_readers
                && *end == previous
            {
                *end = self.source.len();
            }
            self.last_options
                .as_mut()
                .expect("reuse requires memoized options for the current revision")
                .revision = self.revision;
        }
    }

    fn append_prepared_input(&mut self, input: &str, reusable: bool, preserves_exports: bool) {
        if preserves_exports {
            self.append_preserving_exports(input);
        } else {
            self.append(input);
        }
        self.publish_segment("\n", false);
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
        let key = self.checkpoint(key_kind, "", None);
        if self.cache.is_some() || self.pending_cache.is_some() {
            let boundary = self.source.inference_len() as u64;
            self.source
                .revisions()
                .boundaries
                .update(&boundary.to_le_bytes());
        }
        let cached: Option<DeclarationCheckpoint> =
            key.as_ref().and_then(|key| self.cache.as_ref()?.get(key));
        if cached.is_some()
            && let Some(metrics) = &mut self.metrics
        {
            metrics.declaration_cache_hits += 1;
        }
        let (inferred, reuse) = if let Some(cached) = cached {
            self.declaration_index = syntax::DeclarationIndex::default();

            (Arc::new(cached.options.apply(config)), cached.reuse)
        } else {
            let result = self.scan_boundary(config, location);
            let retry = self.source.has_compactions() && result.is_err();
            let projected = self.source.has_compactions() && !retry;
            let (inferred, independent_append_safe, inferred_boundary) = if retry {
                self.scan_declarations(config, location, InferenceSource::RawRetry)
            } else {
                result
            }
            .map_err(|error| format!("{}: project declarations: {error}", path.display()))?;
            let reader_settled = if retry {
                self.raw_declarations
                    .as_deref()
                    .is_some_and(syntax::DeclarationIndex::reader_settled)
            } else {
                self.declaration_index.reader_settled()
            };
            let boundary = if self.boundary_policy_refused {
                syntax::DeclarationReuseBoundary::PolicyRefused
            } else if !projected || self.source.unshifted.is_some() && self.source.ends_with('\n') {
                inferred_boundary
            } else if reader_settled || !self.source.ends_with('\n') {
                syntax::DeclarationReuseBoundary::Pending
            } else {
                self.raw_boundary(config)
            };
            let reuse = DeclarationReuse {
                boundary,
                independent_append_safe,
                reader_settled,
            };
            if let (Some(cache), Some(key)) = (&mut self.cache, key) {
                cache.put(
                    key,
                    &DeclarationCheckpoint {
                        options: InferredSyntax::from_config(&inferred),
                        reuse,
                    },
                );
            }
            (inferred, reuse)
        };
        self.boundary_policy_refused |=
            reuse.boundary == syntax::DeclarationReuseBoundary::PolicyRefused;
        let options = self
            .last_options
            .as_ref()
            .filter(|memo| same_loader_settings(&memo.options, &inferred))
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
            reuse,
            compiled,
        });
        Ok(options)
    }

    fn scan_boundary(
        &mut self,
        config: &Config,
        location: DeclarationBoundary,
    ) -> Result<(Arc<Config>, bool, syntax::DeclarationReuseBoundary), crate::FormatError> {
        let view = if self.source.has_compactions() {
            InferenceSource::Projected
        } else {
            if let Some(state) = self.accept_prediction(config) {
                if self.metrics.is_some() {
                    telemetry::ReplaySummary::report_reader(&self.export_index);
                }
                return Ok((
                    state.options(config, location != DeclarationBoundary::RootEnd),
                    state.independent,
                    state.boundary,
                ));
            }
            InferenceSource::Original
        };
        self.scan_declarations(config, location, view)
    }

    fn scan_declarations(
        &mut self,
        config: &Config,
        location: DeclarationBoundary,
        view: InferenceSource,
    ) -> Result<(Arc<Config>, bool, syntax::DeclarationReuseBoundary), crate::FormatError> {
        let started = self.metrics.as_ref().map(|_| Instant::now());
        let projected = view == InferenceSource::Projected;
        let raw = view == InferenceSource::RawRetry;
        let reader = if raw {
            self.raw_declarations.get_or_insert_default().as_mut()
        } else {
            &mut self.declaration_index
        };
        let index = if projected {
            self.projected_exports.get_or_insert_default().as_mut()
        } else {
            &mut self.export_index
        };
        let prefix = if raw {
            self.source.trusted_raw(index)
        } else {
            self.source.trusted_inference(reader)
        };
        let unshifted = if projected {
            self.source.whitespace_protection(reader, config)
        } else {
            None
        };
        let source = if projected {
            self.source.inference()
        } else {
            &*self.source
        };
        let end = source.len();
        let receipt = if projected {
            prefix
        } else {
            self.source.trusted_raw(index)
        };
        if let Some(revision) = receipt.filter(|revision| revision.end == end)
            && !reader.has_offer(revision, config)
            && let Some(ranges) = index.settled_protection(revision, config)
        {
            reader.supply_revision(revision, config, ranges);
        }
        reader.offer_prefix(prefix);
        let mut snapshot = None;
        let mut dispatched = false;
        let result = if location == DeclarationBoundary::RootEnd {
            reader.infer_file_options(source, config, Some(index))
        } else if !projected && let Some(exports) = self.snapshots.at(end) {
            if self.trace.is_some() {
                eprintln!("trace: project-export-reuse: end={end}");
            }
            reader.infer_with_known_exports(source, config, exports)
        } else {
            dispatched = true;
            reader.infer_with_export_index(source, config, index, &mut snapshot)
        };
        let published = reader
            .published_revision()
            .filter(|revision| result.is_ok() && revision.end == end);
        if !raw {
            self.source.inference_receipt = published.map(|revision| revision.digest);
        }
        if projected {
            self.source.unshifted = unshifted.and_then(|ranges| {
                let revision = published?;
                let verified = reader.protected_revision(revision, config)?;
                Arc::ptr_eq(&ranges, &verified).then_some((revision, self.source.len()))
            });
        } else if let Some(revision) = published {
            if index.input.revision() == Some(revision) {
                self.source.raw_receipt = Some(revision.digest);
            }
            if let Some(exports) = snapshot {
                self.snapshots.stage(end, Arc::new(exports));
            }
        }
        if let (Some(metrics), Some(start)) = (&mut self.metrics, started) {
            let mut elapsed = start.elapsed();
            if dispatched {
                elapsed = elapsed.saturating_sub(index.last_export_elapsed);
                metrics.record_export_index(index, end);
                if projected {
                    metrics.projected_lexed_bytes += index.last_lexed_bytes();
                }
            }
            if raw {
                metrics.projection_retries += 1;
                metrics.projection_retry_scanned += reader.scan_work().0;
            }
            Self::record_declaration_work(metrics, reader, end, elapsed);
        }
        let (options, safe, boundary) = result?;
        let options = Arc::new(options);
        if raw
            && self.replay.blocked()
            && location == DeclarationBoundary::Current
            && boundary == syntax::DeclarationReuseBoundary::Safe
        {
            self.raw_restart = published.map(|revision| (revision, Arc::clone(&options)));
        }
        Ok((options, safe, boundary))
    }

    fn resume_segments(&mut self, config: &Config) {
        if !self.replay.blocked() || self.boundary_policy_refused {
            return;
        }
        if let Some(metrics) = &mut self.metrics {
            metrics.segment_probes += 1;
        }
        let end = self.source.len();
        let Some(memo) = self
            .last_options
            .as_ref()
            .filter(|memo| memo.revision == self.revision)
        else {
            return;
        };
        let safe = memo.reuse.boundary == syntax::DeclarationReuseBoundary::Safe;
        let Some(exports) = self.snapshots.at(end) else {
            return;
        };
        let Some(revision) = self.source.trusted_raw(&self.export_index) else {
            return;
        };
        let reader = if self.source.has_compactions() {
            let Some((saved, options)) = &self.raw_restart else {
                return;
            };
            if *saved != revision
                || options.project.engine != memo.options.project.engine
                || options.syntax != memo.options.syntax
                || options.protect != memo.options.protect
            {
                return;
            }
            if !safe
                && (memo.reuse.boundary != syntax::DeclarationReuseBoundary::Pending
                    || !self
                        .source
                        .trusted_inference(&self.declaration_index)
                        .is_some_and(|projected| {
                            projected.end == self.source.inference_len()
                                && self
                                    .declaration_index
                                    .sealed_for_segments(projected, config)
                        }))
            {
                return;
            }
            let Some(reader) = self.raw_declarations.as_deref() else {
                return;
            };
            reader
        } else {
            if !safe || self.source.trusted_inference(&self.declaration_index) != Some(revision) {
                return;
            }
            &self.declaration_index
        };
        if revision.end != end
            || !self.source.ends_with('\n')
            || !reader.sealed_for_segments(revision, config)
            || !self
                .export_index
                .sealed_for_segments(revision, config, |bytes| self.source.slice(bytes))
        {
            return;
        }
        if let Some(at) = self
            .replay
            .resume_at(end, &memo.options, exports, &self.binding_targets)
            && let Some(metrics) = &mut self.metrics
        {
            metrics.segment_resumes += 1;
            metrics.segment_frozen_bytes += end - at;
            eprintln!("trace: project-segment-resume: blocked={at}, resumed={end}");
        }
    }

    fn isolated_declarations(
        &self,
        suffix: &str,
        config: &Config,
        plan: &blocks::SegmentPlan<'_>,
    ) -> Option<Arc<Config>> {
        self.last_options
            .as_ref()
            .filter(|memo| memo.revision == self.revision)?;
        let reader = &self.declaration_index;
        let revision = self.source.trusted_inference(reader)?;
        if revision.end < suffix.len()
            || revision.end != self.source.inference_len()
            || !self.source.ends_with('\n')
            || !reader.allows_whitespace_append()
            || !reader.sealed_for_segments(revision, config)
            || !self.source.preview_needs_join(suffix)
        {
            return None;
        }
        let options = plan.literal_preview(self, suffix);
        if self.metrics.is_some() {
            eprintln!(
                "trace: project-preview-segment: start={}, input={}, accepted={}",
                revision.end,
                suffix.len(),
                options.is_some(),
            );
        }
        options.map(Arc::new)
    }

    fn preview_declarations(
        reader: &mut syntax::DeclarationIndex,
        input: &mut SourceSegments<'_>,
        config: &Config,
        index: &mut crate::source_model::ProjectExportIndex,
        dynamic: bool,
        metrics: Option<&mut ProjectMetrics>,
    ) -> Result<(Arc<Config>, Option<DeclarationSnapshot>), crate::FormatError> {
        let source = input.transaction_text();
        let mut snapshot = None;
        let before = index.protection_work();
        let inferred = if dynamic {
            reader.infer_with_export_index(source, config, index, &mut snapshot)
        } else {
            reader.infer_file_options(source, config, Some(index))
        };
        if let Some(metrics) = metrics {
            let after = index.protection_work();
            metrics.reader_preview_visited += after.visited - before.visited;
            if after.signal_input != before.signal_input {
                metrics.reader_preview_lexed += index.last_lexed_bytes();
            }
        }
        inferred.map(|(options, _, _)| (Arc::new(options), snapshot))
    }

    #[expect(
        clippy::too_many_lines,
        reason = "A preview must publish the reader, joined text and exports from the same raw or projected attempt."
    )]
    fn prepare_prefix<'a>(
        &mut self,
        suffix: &'a str,
        path: &Path,
        config: &Config,
        dynamic: bool,
    ) -> Result<PreparedPrefix<'a>, String> {
        if let Some(metrics) = &mut self.metrics {
            metrics.prefix_calls += 1;
        }
        self.resume_segments(config);
        let plan = self.plan_segment(suffix);
        let base = self.revision;
        let prepared = |options, commit, plan: blocks::SegmentPlan<'a>| PreparedPrefix {
            segment: suffix,
            joined: None,
            base,
            dynamic: None,
            controls: plan.controls,
            bindings: plan.bindings,
            options,
            commit,
        };
        if let Some(memo) = &self.last_options
            && memo.revision == base
            && (suffix.is_empty() || plan.retain_options)
        {
            let commit = if plan.extend {
                PrefixCommit::Reuse
            } else {
                PrefixCommit::Recompute
            };
            return Ok(prepared(Arc::clone(&memo.options), commit, plan));
        }
        let preview_started = self.metrics.as_ref().map(|_| Instant::now());
        if let Some(metrics) = &mut self.metrics {
            metrics.prefix_preview_calls += 1;
            metrics.prefix_input_bytes += suffix.len();
        }
        let key = self.checkpoint(if dynamic { 3 } else { 6 }, suffix, plan.digest);
        if let Some(options) = key
            .as_ref()
            .and_then(|key| self.cache.as_ref()?.get::<InferredSyntax>(key))
        {
            if let (Some(started), Some(metrics)) = (preview_started, &mut self.metrics) {
                metrics.prefix_elapsed += started.elapsed();
            }
            return Ok(prepared(
                Arc::new(options.apply(config)),
                PrefixCommit::Recompute,
                plan,
            ));
        }
        if !dynamic && let Some(options) = self.isolated_declarations(suffix, config, &plan) {
            if let (Some(started), Some(metrics)) = (preview_started, &mut self.metrics) {
                metrics.prefix_elapsed += started.elapsed();
            }
            return Ok(prepared(options, PrefixCommit::Recompute, plan));
        }
        let mut preview_index = self.declaration_index.clone();
        preview_index.offer_prefix(self.source.trusted_inference(&preview_index));
        preview_index.mark_loader(self.source.inference_len() + suffix.len());
        let compacted = self.source.has_compactions();
        let mut preview_exports = dynamic.then(|| {
            self.dynamic_inputs
                .take()
                .unwrap_or_else(|| dynamic_inputs::DynamicInputs::seeded(self))
        });
        let (mut inferred, mut joined) = {
            let index = match (preview_exports.as_mut(), compacted) {
                (Some(state), true) => state.projected_exports.get_or_insert_default().as_mut(),
                (Some(state), false) => &mut state.exports,
                (None, true) => self.projected_exports.get_or_insert_default().as_mut(),
                (None, false) => &mut self.export_index,
            };
            let mut preview = self.source.inference_preview(suffix);
            let result = Self::preview_declarations(
                &mut preview_index,
                &mut preview,
                config,
                index,
                dynamic,
                self.metrics.as_mut(),
            );
            (result, preview.into_joined(self.metrics.as_mut()))
        };
        let raw_retry = compacted && inferred.is_err();
        if raw_retry {
            preview_index = self
                .raw_declarations
                .as_deref()
                .cloned()
                .unwrap_or_default();
            preview_index.offer_prefix(self.source.trusted_raw(&self.export_index));
            preview_index.mark_loader(self.source.len() + suffix.len());
            let mut preview = self.source.raw_preview(suffix);
            inferred = Self::preview_declarations(
                &mut preview_index,
                &mut preview,
                config,
                preview_exports
                    .as_mut()
                    .map_or(&mut self.export_index, |state| &mut state.exports),
                dynamic,
                self.metrics.as_mut(),
            );
            joined = preview.into_joined(self.metrics.as_mut());
            if let Some(metrics) = &mut self.metrics {
                metrics.preview_retries += 1;
                metrics.preview_retry_scanned += preview_index.scan_work().0;
            }
        }
        if let (Some(cache), Some(key), Ok((options, _))) = (&mut self.cache, key, &inferred) {
            cache.put(key, &InferredSyntax::from_config(options));
        }
        if let (Some(started), Some(metrics)) = (preview_started, &mut self.metrics) {
            metrics.prefix_elapsed += started.elapsed();
        }
        inferred
            .map(|(options, snapshot)| {
                let commit = if raw_retry {
                    PrefixCommit::Raw(Box::new(PrefixPublication {
                        reader: preview_index,
                        exports: snapshot,
                    }))
                } else if compacted {
                    PrefixCommit::Projected(Box::new(preview_index))
                } else {
                    PrefixCommit::Publish(Box::new(PrefixPublication {
                        reader: preview_index,
                        exports: snapshot,
                    }))
                };
                let mut prefix = prepared(options, commit, plan);
                if !compacted || raw_retry {
                    prefix.joined = joined;
                }
                prefix.dynamic = preview_exports;
                prefix
            })
            .map_err(|error| format!("{}: project declarations: {error}", path.display()))
    }

    fn commit_prefix(&mut self, mut prefix: PreparedPrefix<'_>, config: &Config) {
        if self.revision != prefix.base {
            self.append(prefix.segment);
            return;
        }
        if let Some(joined) = prefix.joined.take() {
            self.source.offered = Some(SegmentOffer::Joined(joined));
        }
        self.append_block(
            prefix.segment,
            prefix.reusable(self.revision),
            prefix.bindings,
        );
        if let Some(mut inputs) = prefix.dynamic {
            inputs.commit(self.source.len());
            self.dynamic_inputs = Some(inputs);
        }
        self.declaration_index
            .mark_loader(self.source.inference_len());
        let (mut reader, exports) = match prefix.commit {
            PrefixCommit::Publish(publication) if !self.source.has_compactions() => {
                (publication.reader, publication.exports)
            }
            PrefixCommit::Raw(mut publication) if self.source.has_compactions() => {
                if let Some(revision) = publication.reader.published_revision()
                    && revision == self.current_revision()
                    && publication
                        .reader
                        .protected_revision(revision, config)
                        .is_some()
                {
                    if self.export_index.input.revision() == Some(revision) {
                        self.source.raw_receipt = Some(revision.digest);
                    }
                    publication.reader.mark_loader(revision.end);
                    self.raw_declarations = Some(Box::new(publication.reader));
                    if let Some(exports) = publication.exports {
                        self.snapshots.stage(revision.end, Arc::new(exports));
                    }
                }
                return;
            }
            PrefixCommit::Projected(reader) if self.source.has_compactions() => (*reader, None),
            _ => return,
        };
        if let Some(revision) = reader.published_revision()
            && revision.end == self.source.inference_len()
            && let Some(protected) = reader.protected_revision(revision, config)
        {
            if !self.source.has_compactions()
                && self.export_index.input.revision() == Some(revision)
            {
                self.source.raw_receipt = Some(revision.digest);
                if exports.is_none()
                    && !self.source.ends_with('\n')
                    && !reader.reader_settled()
                    && self.declaration_index.reader_settled()
                    && self
                        .source
                        .trusted_inference(&self.declaration_index)
                        .is_some_and(|anchor| !reader.advances_reader(anchor.end))
                    && self
                        .export_index
                        .settled_protection(revision, config)
                        .is_some_and(|ranges| Arc::ptr_eq(&ranges, &protected))
                {
                    return;
                }
            }
            self.source.inference_receipt = Some(revision.digest);
            reader.mark_loader(revision.end);
            self.declaration_index = reader;

            if let Some(exports) = exports {
                let exports = Arc::new(exports);
                self.snapshots.stage(revision.end, exports);
            }
        }
    }

    fn literal_inputs(&self, source: &str) -> Result<ParsedInputs, String> {
        let memo = self.last_options.as_ref().expect("input options inferred");
        debug_assert_eq!(memo.revision, self.revision);

        let Some(compiled) = &memo.compiled else {
            return literal_inputs(source, &memo.options);
        };
        let options = macro_protected_config(&memo.options);
        if self
            .declaration_index
            .published_revision()
            .is_some_and(|revision| revision.end == source.len())
            && let Some(ranges) = self.declaration_index.protected_prefix(source, &options)
        {
            return literal_inputs_from_ranges(source, &options, compiled, ranges, None);
        }
        literal_inputs_with_syntax(source, &options, compiled)
    }
}

fn scalar_binding_command(name: &str) -> bool {
    syntax::allocates_register(name)
        || matches!(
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

    // Only build a complete graph for a selected main with a possible line
    // reader. Actual imports and their activation points come from that graph.
    fn has_line_reader(
        &mut self,
        path: &Path,
        file: &ImportSource,
        config: &CompiledConfig,
    ) -> bool {
        let source = file.text.as_str();
        if !file.candidates.iter().any(|input| {
            matches!(
                input.loader_command(source, &config.config.syntax),
                Some("input" | "include")
            )
        }) {
            return false;
        }
        let preamble_end = source.find(r"\begin{document}").unwrap_or(source.len());
        source.contains(r"\verbatim@start")
            || file.candidates.iter().any(|input| {
                let Some(command @ ("usepackage" | "RequirePackage" | "documentclass" | "input")) =
                    input.loader_command(source, &config.config.syntax)
                else {
                    return false;
                };
                if command == "input" && input.span.start >= preamble_end {
                    return false;
                }
                let names = input.name(source, command);
                self.loader_paths(&names, command, path, path, &config.config.syntax, None)
                    .is_ok_and(|paths| {
                        paths.iter().any(|target| {
                            self.sources
                                .with_bytes(target, |bytes| {
                                    memchr::memmem::find(bytes, br"\verbatim@start").is_some()
                                })
                                .unwrap_or(false)
                        })
                    })
            })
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
            matches!(loader, "input" | "include" | "InputIfFileExists")
                || input.name(source, loader).split(',').any(|name| {
                    self.input_path(name, path, root, false)
                        .ok()
                        .flatten()
                        .is_some()
                })
        };
        let Some(first) = file.candidates.iter().find(|input| viable(input)) else {
            return false;
        };
        let parse =
            |text: &str| literal_inputs_with_syntax(text, &config.config, config.compiled_syntax());
        if let Some(prefix) = first.leading_line(source, &config.config)
            && parse(prefix).is_ok_and(|parsed| parsed.contains(first))
        {
            return true;
        }
        parse(source).map_or(true, |parsed| parsed.inputs.iter().any(viable))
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

    #[expect(
        clippy::too_many_lines,
        reason = "The input stack shares active paths, pending children and timing across traversal steps."
    )]
    fn expand_inputs(
        &mut self,
        root: &Path,
        input_source: Arc<ImportSource>,
        (compiled, config): (&CompiledConfig, &Config),
        graph: &mut InputGraph,
        schedule: Option<&dyn Fn(Arc<ProtectionRun>)>,
        ready: &mut CaptureReady<'_>,
    ) -> Result<(), String> {
        let mut tick = graph.metrics.as_ref().map(|_| Instant::now());
        let mut mark =
            |graph: &mut InputGraph, field: fn(&mut ProjectMetrics) -> &mut std::time::Duration| {
                if let (Some(last), Some(metrics)) = (&mut tick, &mut graph.metrics) {
                    let now = Instant::now();
                    *field(metrics) += now.duration_since(*last);
                    *last = now;
                }
            };
        let mut active = HashSet::from([root.to_path_buf()]);
        let mut stack = vec![InputFrame::start(
            root.to_path_buf(),
            input_source,
            config,
            config,
            Some(compiled),
            graph,
            false,
        )];
        mark(graph, |metrics| &mut metrics.enter_elapsed);
        while let Some((frame, parents)) = stack.split_last_mut() {
            if let (Some(run), Some(schedule)) = (&graph.protection_run, schedule)
                && run.refill_due()
            {
                schedule(Arc::clone(run));
            }
            if let Some(pending) = &mut frame.pending {
                let options = Arc::clone(&pending.options);
                if let Some(child) = pending.children.next() {
                    let at = frame.file.candidates[frame.next - 1].span.start;
                    let (input, label) =
                        self.read_child(&child, &frame.file.text[..at], config, graph.inputenc);
                    if graph.all_members {
                        graph
                            .input_labels
                            .entry(child.clone())
                            .or_insert_with(|| label.map(str::to_owned));
                    }
                    active.insert(child.clone());
                    let mut entered = InputFrame::new(child, input?, config, &options, graph);
                    if std::mem::take(&mut pending.forward_stop) {
                        let limit = physical_line_end(&entered.file.text, 0);
                        if entered.file_endinput.is_none_or(|stop| stop.at >= limit) {
                            entered.file_endinput = Some(FileStop::first_line(limit));
                        }
                    }
                    stack.push(entered);
                    mark(graph, |metrics| &mut metrics.enter_elapsed);
                } else {
                    let before = pending.before.take();
                    frame.finish_loader(before, config, graph);
                    mark(graph, |metrics| &mut metrics.return_elapsed);
                }
            } else {
                let pending =
                    self.next_loader(frame, root, (compiled, config), &active, graph, schedule)?;
                mark(graph, |metrics| &mut metrics.resolve_elapsed);
                if let Some(mut pending) = pending {
                    let branch = pending.branch.take();
                    frame.pending = Some(pending);
                    if let Some(file) = branch {
                        let entered = InputFrame::start(
                            frame.path.clone(),
                            file,
                            config,
                            config,
                            None,
                            graph,
                            true,
                        );
                        stack.push(entered);
                    }
                    continue;
                }
                let mut next_sibling = parents
                    .last()
                    .and_then(|parent| parent.pending.as_ref())
                    .is_some_and(|pending| pending.children.len() != 0);
                if frame.path != root && frame.document_end.is_none() {
                    let cut = if frame.capture || next_sibling {
                        DocumentCut::File
                    } else {
                        DocumentCut::Return
                    };
                    frame.find_document_end(cut, compiled, graph);
                }
                if matches!(frame.document_end, Some(ProjectDocumentEnd::Child(_))) {
                    InputFrame::stop_ancestors(&mut stack, root);
                    next_sibling = false;
                }
                let frame = stack
                    .pop()
                    .expect("the current frame remains on the stack until finished");
                if !frame.inline_branch {
                    active.remove(&frame.path);
                }
                let complete = frame.finish(root, config, graph, ready, next_sibling)?;
                mark(graph, |metrics| &mut metrics.finish_elapsed);
                if complete {
                    InputFrame::report_ancestors(&stack, graph);
                    break;
                }
            }
        }
        Ok(())
    }
}

impl InputFrame {
    fn report_ancestors(stack: &[Self], graph: &mut InputGraph) {
        if let Some(metrics) = &mut graph.metrics {
            for ancestor in stack {
                ancestor.loaders.record_work(metrics);
            }
        }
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
    }

    fn stop_ancestors(stack: &mut [Self], root: &Path) {
        for parent in stack.iter_mut().rev().skip(1) {
            let end = parent.file.candidates[parent.next - 1].span.end;
            parent.document_end = Some(if parent.path == root {
                ProjectDocumentEnd::Root(end)
            } else {
                ProjectDocumentEnd::Loader(end)
            });
            parent.file_endinput = Some(FileStop::hard(end));
            if let Some(pending) = &mut parent.pending {
                pending.children = Vec::new().into_iter();
            }
        }
    }

    fn new(
        path: PathBuf,
        file: Arc<ImportSource>,
        config: &Config,
        endinput_config: &Config,
        graph: &mut InputGraph,
    ) -> Self {
        Self::start(path, file, config, endinput_config, None, graph, false)
    }

    fn entry_events(
        graph: &mut InputGraph,
        config: &Config,
    ) -> Vec<crate::config::VerbReaderEvent> {
        let mut events = Vec::new();
        let characters = (!graph.characters.is_default() || graph.characters.has_bindings())
            .then(|| Box::new(graph.characters.clone()));
        let active = graph
            .active_verb_readers(config)
            .filter(|active| !active.is_empty());
        if active.is_some() || characters.is_some() {
            events.push(crate::config::VerbReaderEvent {
                at: 0,
                loader: None,
                characters,
                active: active.map(<[_]>::to_vec),
                short_verbs: None,
            });
        }
        events
    }

    fn start(
        path: PathBuf,
        file: Arc<ImportSource>,
        config: &Config,
        endinput_config: &Config,
        root_config: Option<&CompiledConfig>,
        graph: &mut InputGraph,
        inline_branch: bool,
    ) -> Self {
        graph.trace_enter();
        if graph.cache.is_some() && !inline_branch {
            graph.replay.enter(&path);
        }
        if graph.all_members && graph.cache.is_some() && !inline_branch {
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
            && !inline_branch
            && !graph.files.contains_key(&path);
        let entry = if capture {
            let snapshot = graph.declaration_snapshot(config);
            graph.timeline.record(snapshot)
        } else {
            0
        };
        let verb_reader_events = Self::entry_events(graph, config);
        let short_verbs = graph.active_short_verbs(config);
        let endinput_config = graph
            .last_options
            .as_ref()
            .filter(|memo| memo.revision == graph.revision)
            .map_or(endinput_config, |memo| memo.options.as_ref());
        let loaders = LoaderRun::default();
        let file_endinput =
            if has_file_stop(&file.text) || graph.characters.custom_sequence(&file.text) {
                let mut reader_config = Cow::Borrowed(endinput_config);
                if let Some(active) = &short_verbs {
                    reader_config
                        .to_mut()
                        .syntax
                        .entry_short_verbs
                        .clone_from(active);
                }
                if !verb_reader_events.is_empty() {
                    reader_config
                        .to_mut()
                        .syntax
                        .verb_reader_events
                        .clone_from(&verb_reader_events);
                }
                let cut = loaders.local.borrow_mut().get_or_insert_default().read(
                    &file.text,
                    file.text.len(),
                    &reader_config,
                    None,
                );
                match cut {
                    Ok(cut) => cut
                        .endinput
                        .map(|at| FileStop::command(&file.text, at, &reader_config)),
                    Err(_) => root_config.and_then(|compiled| {
                        crate::layout::inactive_tail(&file.text, config, Some(compiled))
                            .map(FileStop::hard)
                    }),
                }
            } else {
                None
            };
        Self {
            inline_branch,
            character_scopes: None,
            verb_reader_events,
            local: LocalReaders {
                copies: !file.candidates.is_empty() && may_copy_verb(&file.text),
                short_verbs: !file.candidates.is_empty() && mentions_short_verbs(&file.text),
            },
            document_end: None,
            document_end_checked: 0,
            document_end_candidate_cursor: 0,
            document_end_index: None,
            document_end_pending: Vec::new(),
            short_verbs,
            path,
            file,
            capture,
            cursor: 0,
            next: 0,
            loaders,
            pending: None,
            entry,
            imports: Vec::new(),
            file_endinput,
        }
    }
}

fn has_file_stop(text: &str) -> bool {
    text.contains(r"\endinput")
        || crate::source::character_reader::CARETS
            .find(text.as_bytes())
            .is_some()
        || crate::source::character_reader::CATCODE
            .find(text.as_bytes())
            .is_some()
            && syntax::has_custom_superscript(text)
}

#[derive(Clone, Copy)]
struct FileStop {
    at: usize,
    resume: usize,
    limit: usize,
    pending: bool,
}

impl FileStop {
    const fn hard(at: usize) -> Self {
        Self {
            at,
            resume: at,
            limit: at,
            pending: false,
        }
    }

    const fn first_line(limit: usize) -> Self {
        Self {
            at: 0,
            resume: 0,
            limit,
            pending: true,
        }
    }

    fn literal(text: &str, at: usize) -> Option<Self> {
        let command = r"\endinput";
        text.get(at..)?.starts_with(command).then(|| Self {
            at,
            resume: at + command.len(),
            limit: physical_line_end(text, at),
            pending: true,
        })
    }

    fn command(text: &str, at: usize, config: &Config) -> Self {
        if let Some(stop) = Self::literal(text, at) {
            return stop;
        }
        let limit = physical_line_end(text, at);
        let command = r"\endinput";
        let resume = {
            let document = crate::source_document::SourceDocument::new(text).with_reader(config);
            let Some(offset) = document.to_analysis_range(at..at).map(|range| range.start) else {
                return Self::hard(at);
            };
            let Some(end) = document
                .analysis_text()
                .get(offset..)
                .filter(|tail| tail.starts_with(command))
                .and_then(|_| document.to_source_offset(offset + command.len()))
                .filter(|&end| at < end && end <= limit)
            else {
                return Self::hard(at);
            };
            end
        };
        Self {
            at,
            resume,
            limit,
            pending: true,
        }
    }
}

fn project_file_segment(source: &str, start: usize, stop: Option<FileStop>) -> Cow<'_, str> {
    let Some(stop) = stop else {
        return Cow::Borrowed(source);
    };
    let local = |offset: usize| offset.saturating_sub(start).min(source.len());
    let at = local(stop.at);
    let resume = local(stop.resume);
    let limit = local(stop.limit);
    if at == resume && limit == source.len() {
        return Cow::Borrowed(source);
    }
    let mut projected = String::with_capacity(source.len());
    projected.push_str(&source[..at]);
    projected.extend(std::iter::repeat_n(' ', resume - at));
    projected.push_str(&source[resume..limit]);
    projected.extend(source.as_bytes()[limit..].iter().map(|byte| {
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
        if frame.next >= input_source.candidates.len() {
            return Ok(None);
        }
        let mut reader_state = None;
        let mut missing = None::<MissingInput<'_>>;
        while let Some(input) = input_source.candidates.get(frame.next) {
            if input.span.start < cursor {
                frame.next += 1;
                continue;
            }
            if frame
                .file_endinput
                .is_some_and(|stop| input.span.start >= stop.limit)
            {
                break;
            }
            if frame.path != root && frame.document_end.is_none() {
                frame.find_document_end(DocumentCut::Loader(input.span.start), compiled, graph);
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

            let name = input.name(source, command);
            let dynamic = name.contains('\\');
            let mode = standalone::setting(source, input, command, &name);
            if command == "includestandalone"
                && standalone::call_mode(source, input).unwrap_or(graph.image_mode)
            {
                continue;
            }
            let mut probe = (graph.cache.is_some() || graph.pending_cache.is_some())
                .then(declared::PathProbe::default);
            let package = if probe.is_none()
                && matches!(
                    command,
                    "usepackage" | "RequirePackage" | "RequirePackageWithOptions"
                )
                && name.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b',')
                }) {
                let result = self.loader_paths(&name, command, path, root, &config.syntax, None);
                if result.as_ref().is_ok_and(Vec::is_empty) && mode.is_none() {
                    continue;
                }
                Some(result)
            } else {
                None
            };
            let readers = reader_state.get_or_insert_with(|| FrameReaders {
                carry: frame
                    .loaders
                    .returned_reader(graph, config, compiled.compiled_syntax()),
                ..FrameReaders::default()
            });
            let after_stop = frame.file_endinput.filter(|stop| {
                stop.pending && stop.at < stop.resume && stop.resume <= input.span.start
            });
            let visibility = if after_stop.is_some() {
                LoaderVisibility::Unverified
            } else {
                readers.check(frame, input, config, compiled.compiled_syntax())
            };
            if matches!(visibility, LoaderVisibility::Masked) {
                continue;
            }
            let literal_paths = if dynamic {
                Vec::new()
            } else if let Some(package) = package {
                package?
            } else {
                let tracked = probe.is_some();
                let simple = matches!(command, "input" | "include") && !name.contains(',');
                if simple
                    && let Some(prior) = &missing
                    && prior.matches(self, &name, tracked)?
                {
                    continue;
                }
                let repeated = simple
                    && input_source
                        .candidates
                        .get(frame.next)
                        .is_some_and(|next| next.operand(source) == name);
                let mut transient = (repeated && !tracked).then(declared::PathProbe::default);
                let reads = probe.as_mut().or(transient.as_mut());
                let paths = self.loader_paths(&name, command, path, root, &config.syntax, reads)?;
                if paths.is_empty() && mode.is_none() && command != "InputIfFileExists" {
                    if repeated && let Some(reads) = probe.as_ref().or(transient.as_ref()) {
                        missing =
                            MissingInput::capture(self, input.operand(source), reads, tracked);
                    }
                    if let Some(probe) = probe {
                        self.path_reads.commit(probe);
                    }
                    continue;
                }
                paths
            };
            // Read only as far as this candidate. Later text can use raw
            // environments whose definitions have not been imported yet.
            let options = graph.infer(path, config)?;
            let started = graph.metrics.as_ref().map(|_| Instant::now());
            let located = match visibility {
                _ if after_stop.is_some() => {
                    let prefix = project_file_segment(&source[..input.span.end], 0, after_stop);
                    let settings = frame.reader_options(&options);
                    let returned = readers
                        .carry
                        .as_ref()
                        .map(|carry| (cursor, carry, readers.message_end));
                    read_loader_segment(&prefix, &settings, compiled.compiled_syntax(), returned)
                        .ok()
                        .filter(|parsed| parsed.contains(input))
                        .map(|parsed| {
                            readers.active_depth = parsed.inherited_at(input.span.start);
                            parsed.document_start
                        })
                }
                LoaderVisibility::Located(position) if same_loader_settings(&options, config) => {
                    Some(position.document_start)
                }
                LoaderVisibility::Absent if same_loader_settings(&options, config) => None,
                _ => frame.loaders.locate(graph, &input_source, index, &options),
            };
            if let Some(start) = started {
                eprintln!(
                    "trace: project-loader: elapsed={:.3} ms",
                    start.elapsed().as_secs_f64() * 1000.0
                );
            }
            let Some(document_start) = located else {
                continue;
            };
            let segment = project_file_segment(
                &source[cursor..input.span.start],
                cursor,
                frame.file_endinput,
            );
            let mut prefix = graph.prepare_prefix(&segment, path, config, dynamic)?;
            if prefix.options.syntax.commands.contains_key(command) {
                continue;
            }
            if !dynamic && let Some(probe) = probe.take() {
                self.path_reads.commit(probe);
            }
            if let Some(image) = mode {
                graph.image_mode = image;
            }
            if literal_paths.is_empty() && !dynamic && command != "InputIfFileExists" {
                continue;
            }
            if command == "includestandalone" {
                graph.figures.extend(literal_paths);
                continue;
            }
            if path == root
                && let Some(schedule) = schedule
            {
                for child in &literal_paths {
                    graph.replay.reach(child);
                }
                frame.schedule_protection(graph, index, self, config, schedule);
            }
            let children = if dynamic {
                let name = graph.expand_input_name(&name, &mut prefix, config);
                let paths = self.loader_paths(
                    name.as_deref().unwrap_or(""),
                    command,
                    path,
                    root,
                    &config.syntax,
                    probe.as_mut(),
                )?;
                if let Some(probe) = probe {
                    self.path_reads.commit(probe);
                }
                paths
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
            let capture = frame.capture && (!children.is_empty() || command == "InputIfFileExists");
            if let Some(scopes) = &mut frame.character_scopes {
                scopes.advance(&mut graph.characters, &segment);
            } else if graph.characters.has_bindings() || CharacterScopes::has_assignment(&segment) {
                frame.character_scopes.get_or_insert_default().advance(
                    &mut graph.characters,
                    &project_file_segment(&source[..input.span.start], 0, frame.file_endinput),
                );
            }
            if frame
                .file_endinput
                .is_some_and(|stop| stop.at < input.span.end)
            {
                graph.replay.disable_segments();
            }
            let before = frame.append_loader(graph, input, config, prefix, command, capture);
            frame.loaders.child_start = Some(graph.source.len());
            frame.loaders.active_depth = readers.active_depth;
            let branch = input
                .branch(source, !children.is_empty())
                .map(|text| Arc::new(ImportSource::new(Arc::new(text.to_owned()))));
            let children = self.pending_children(children, active, graph.lazy_children);
            let forward_stop = !children.is_empty() && frame.forward_stop(input.span.start, config);
            return Ok(Some(PendingLoader {
                branch,
                forward_stop,
                characters: graph.characters.clone(),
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

#[derive(Clone, Copy)]
struct LoaderPosition {
    document_start: Option<usize>,
}

enum LoaderVisibility {
    Masked,
    Located(LoaderPosition),
    Absent,
    Unverified,
}

fn same_loader_settings(inferred: &Config, base: &Config) -> bool {
    inferred.project.engine == base.project.engine
        && inferred.syntax == base.syntax
        && inferred.protect == base.protect
        && inferred.code.expl3 == base.code.expl3
        && inferred.code.macro_bodies == base.code.macro_bodies
}

struct MissingInput<'a> {
    name: &'a str,
    tracked: bool,
    paths: Vec<PathBuf>,
}

impl<'a> MissingInput<'a> {
    fn capture(
        context: &ProjectContext,
        name: &'a str,
        reads: &declared::PathProbe,
        tracked: bool,
    ) -> Option<Self> {
        let mut paths = Vec::new();
        for candidate in reads.missing_candidates()? {
            let key = (candidate.to_owned(), PathBuf::new());
            if !candidate.is_absolute() || context.normalized_paths.get(&key)? != candidate {
                return None;
            }
            paths.push(key.0);
        }
        (!paths.is_empty()).then_some(Self {
            name,
            tracked,
            paths,
        })
    }

    fn matches(&self, context: &ProjectContext, name: &str, tracked: bool) -> Result<bool, String> {
        if self.name != name || self.tracked != tracked {
            return Ok(false);
        }
        {
            let known = context
                .input_paths
                .lock()
                .map_err(|_| "input path index poisoned")?;
            if !self
                .paths
                .iter()
                .all(|path| matches!(known.get(path), Some(None)))
            {
                return Ok(false);
            }
        }
        let files = context
            .sources
            .files
            .lock()
            .map_err(|_| "source slot index poisoned")?;
        Ok(self.paths.iter().all(|path| {
            !files
                .get(path)
                .and_then(|slot| slot.get())
                .is_some_and(Result::is_ok)
        }))
    }
}

struct LoaderLookahead {
    end: usize,
    ranges: Option<Arc<Vec<Range<usize>>>>,
    parsed: OnceLock<Option<Arc<ParsedInputs>>>,
}

#[derive(Default)]
struct FrameReaders<'a> {
    active_depth: usize,
    carry: Option<LoaderCarry>,
    message_end: Option<usize>,
    options: Option<Cow<'a, Config>>,
    lookahead: Option<LoaderLookahead>,
}

impl<'a> FrameReaders<'a> {
    fn needs_lookahead(&self, frame: &InputFrame, input: &Input) -> bool {
        self.carry.is_some()
            || frame.local.copies
            || frame.local.short_verbs
            || !frame.verb_reader_events.is_empty()
            || frame
                .short_verbs
                .as_ref()
                .is_some_and(|verbs| !verbs.is_empty())
            || input.read_through != input.span.end
    }

    fn check(
        &mut self,
        frame: &InputFrame,
        input: &Input,
        config: &'a Config,
        compiled: &syntax::CompiledSyntax,
    ) -> LoaderVisibility {
        if !self.needs_lookahead(frame, input) {
            return LoaderVisibility::Unverified;
        }
        let text = frame.file.text.as_str();
        if let Some(tail) = self.carry.as_ref().and_then(|carry| carry.message) {
            let finish = self
                .message_end
                .get_or_insert_with(|| tail.resume(text, frame.cursor));
            if input.span.start < *finish {
                return LoaderVisibility::Masked;
            }
        }
        let end = memchr::memchr2(b'\n', b'\r', &text.as_bytes()[input.read_through..])
            .map_or(text.len(), |offset| input.read_through + offset);
        let options = self
            .options
            .get_or_insert_with(|| frame.reader_options(config));
        if self.lookahead.as_ref().is_none_or(|prior| prior.end != end) {
            self.lookahead = Some(LoaderLookahead {
                end,
                ranges: frame
                    .loaders
                    .local_ranges(&frame.file, end, options, compiled)
                    .ok(),
                parsed: OnceLock::new(),
            });
        }
        let Some(LoaderLookahead {
            ranges: Some(ranges),
            parsed,
            ..
        }) = &self.lookahead
        else {
            return LoaderVisibility::Unverified;
        };
        if syntax::is_protected(input.span.start, ranges) {
            if input.read_through == input.span.end
                && !text[input.span.end..end].trim().is_empty()
                && (crate::source::character_reader::CARETS
                    .find(&text.as_bytes()[input.span.end..end])
                    .is_some()
                    || options.syntax.has_character_imports())
                && self.carry.is_none()
                && let Ok(prefix) =
                    frame
                        .loaders
                        .local_ranges(&frame.file, input.span.end, options, compiled)
                && !syntax::is_protected(input.span.start, &prefix)
                && let Some(parsed) = frame.loaders.parse_ranges(
                    &text[..input.span.end],
                    options,
                    compiled,
                    &prefix,
                    None,
                )
                && parsed.contains(input)
            {
                self.active_depth = parsed.inherited_at(input.span.start);
                return LoaderVisibility::Located(LoaderPosition {
                    document_start: parsed.document_start,
                });
            }
            return LoaderVisibility::Masked;
        }
        let exact = input.read_through == input.span.end
            && text[input.span.end..end]
                .bytes()
                .all(|byte| byte.is_ascii_whitespace());
        if !exact && self.carry.is_none() {
            return LoaderVisibility::Unverified;
        }
        let returned = self
            .carry
            .as_ref()
            .map(|carry| (frame.cursor, carry, self.message_end));
        let Some(parsed) = parsed.get_or_init(|| {
            frame
                .loaders
                .parse_ranges(&text[..end], options, compiled, ranges, returned)
        }) else {
            return LoaderVisibility::Unverified;
        };
        if !parsed.contains(input) {
            if self.carry.is_some() {
                return LoaderVisibility::Masked;
            }
            return LoaderVisibility::Absent;
        }
        self.active_depth = parsed.inherited_at(input.span.start);
        if !exact {
            return LoaderVisibility::Unverified;
        }
        LoaderVisibility::Located(LoaderPosition {
            document_start: parsed.document_start,
        })
    }
}

impl InputFrame {
    fn forward_stop(&mut self, at: usize, config: &Config) -> bool {
        let Some(stop) = self
            .file_endinput
            .filter(|stop| stop.pending && stop.resume <= at)
        else {
            return false;
        };
        if stop.at != stop.resume {
            let mut text = self.file.text.as_ref().clone();
            text.replace_range(stop.at..stop.resume, &" ".repeat(stop.resume - stop.at));
            self.file = Arc::new(ImportSource {
                text: Arc::new(text),
                candidates: self.file.candidates.clone(),
                may_contain_document_end: self.file.may_contain_document_end,
                document_end_index: OnceLock::new(),
                loaders: OnceLock::new(),
            });
        }
        self.loaders.end = 0;
        self.loaders.verified = false;
        let text = &self.file.text;
        self.file_endinput = if has_file_stop(text) || config.syntax.may_translate_fragment(text) {
            let options = self.reader_options(config);
            self.loaders
                .local
                .borrow_mut()
                .get_or_insert_default()
                .read(text, text.len(), &options, None)
                .ok()
                .and_then(|cut| cut.endinput)
                .map(|start| FileStop::command(text, start, &options))
        } else {
            None
        };
        true
    }

    fn reader_options<'a>(&self, config: &'a Config) -> Cow<'a, Config> {
        let mut options = macro_protected_config(config);
        if let Some(active) = &self.short_verbs {
            options.to_mut().syntax.entry_short_verbs.clone_from(active);
        }
        if options.syntax.verb_reader_events != self.verb_reader_events {
            options
                .to_mut()
                .syntax
                .verb_reader_events
                .clone_from(&self.verb_reader_events);
        }
        options
    }

    fn schedule_protection(
        &self,
        graph: &mut InputGraph,
        index: usize,
        context: &mut ProjectContext,
        config: &Config,
        schedule: &dyn Fn(Arc<ProtectionRun>),
    ) {
        if config.project.encoding.is_none()
            && config.project.encodings.is_empty()
            && (self.capture || graph.lazy_children)
            && self.loaders.verified
            && self.loaders.end >= index + if graph.lazy_children { 2 } else { 3 }
            && graph.protection_run.is_none()
            && (graph.lazy_children || graph.source.len() >= LARGE_PROJECT_PREFIX)
            && graph.schedule_replay()
            && let Some(run) = ProtectionRun::from_leaves(
                graph,
                self,
                &self.file.candidates[index..self.loaders.end],
                context,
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
        mut prefix: PreparedPrefix<'_>,
        command: &str,
        capture: bool,
    ) -> Option<LoaderCheckpoint> {
        let source = self.file.text.as_str();
        let cursor = self.cursor;
        let segment = prefix.segment;
        let carry_readers = graph.verb_readers.is_some()
            && prefix.reusable(graph.revision)
            && graph.source.ends_with('\n')
            && segment.bytes().all(|byte| byte.is_ascii_whitespace())
            && input.plain_file(source, command)
            && !graph.binding_targets.contains(command);
        if carry_readers {
            graph.remember_verb_readers(config);
        }
        let reader_prefix = graph.source.len();
        let reads = if input.operand(source).contains('\\') {
            prefix
                .dynamic
                .as_ref()
                .and_then(|inputs| inputs.reads.as_deref())
        } else {
            Some(&[][..])
        };
        if let Some(bindings) = graph.replay.segment(
            &self.path,
            reader_prefix,
            source,
            cursor..input.span.end,
            Some((input.span.start, command, reads)),
            prefix.controls.take(),
        ) {
            prefix.bindings = Some(bindings);
        }
        let reusable = prefix.reusable(graph.revision);
        graph.source.offer_file(&self.file.text, cursor, segment);
        graph.commit_prefix(prefix, config);
        let before = if capture {
            Some(graph.declaration_snapshot(config))
        } else {
            None
        };
        if command == "InputIfFileExists" {
            graph.replay.disable_segments();
        }
        graph.append_prepared_input(
            if command == "InputIfFileExists" {
                r"\InputIfFileExists{}{}{}"
            } else {
                &source[input.span.clone()]
            },
            reusable,
            reusable
                && input.plain_file(source, command)
                && (command == "include" || syntax::input_package(input.operand(source)).is_none())
                && before.as_ref().is_some_and(|snapshot| {
                    !DeclarationView::from(snapshot.as_ref())
                        .commands
                        .contains_key(command)
                }),
        );
        if carry_readers
            && let Some((end, _)) = &mut graph.verb_readers
            && *end == reader_prefix
        {
            *end = graph.source.len();
        }
        before.map(|snapshot| graph.timeline.checkpoint(snapshot))
    }
}

#[derive(Clone, Copy)]
enum DocumentCut {
    Loader(usize),
    File,
    Return,
}

impl DocumentCut {
    fn limit(self, frame: &InputFrame) -> usize {
        match self {
            Self::Loader(at) => at,
            Self::File | Self::Return => frame
                .file_endinput
                .map_or(frame.file.text.len(), |stop| stop.limit),
        }
    }

    fn preview(self, segment: &str) -> Cow<'_, str> {
        match self {
            Self::Loader(_) => Cow::Borrowed(segment),
            Self::File => Cow::Owned(format!("{segment}\n")),
            Self::Return => Cow::Owned(format!("{segment}\n\n")),
        }
    }
}

#[derive(Default)]
struct DocumentGuard {
    examined: usize,
    ambiguous: bool,
}

impl DocumentGuard {
    fn comment_marker(text: &str, at: usize) -> Option<usize> {
        let line = text[..at].rfind('\n').map_or(0, |last| last + 1);
        let before = text[line..at].trim_start_matches([' ', '\t']);
        let gap = before.strip_prefix('%')?;
        gap.bytes()
            .all(|byte| matches!(byte, b' ' | b'\t'))
            .then_some(at - before.len())
    }

    fn unambiguous(text: &str) -> bool {
        if ["^^", r"\csname", r"\catcode"]
            .iter()
            .any(|needle| memchr::memmem::find(text.as_bytes(), needle.as_bytes()).is_some())
        {
            return false;
        }
        memchr::memmem::find_iter(text.as_bytes(), b"document").all(|at| {
            let after = text[at + "document".len()..].trim_start();
            !after.is_empty()
                && (!after.starts_with('}')
                    || text[..at].ends_with(r"\begin{")
                    || text[..at].ends_with(r"\end{")
                        && Self::comment_marker(text, at - r"\end{".len()).is_some())
        })
    }

    fn permits(&mut self, source: &SourceTape, segment: &str) -> bool {
        if self.ambiguous || !source.ends_with('\n') || !Self::unambiguous(segment) {
            return false;
        }
        let Some(suffix) = source.slice(self.examined..source.len()) else {
            return false;
        };
        self.ambiguous = !Self::unambiguous(&suffix);
        self.examined = source.len();
        !self.ambiguous
    }
}

impl InputGraph {
    fn terminal_comment(
        &mut self,
        segment: &str,
        (at, end): (usize, usize),
        cut: DocumentCut,
        config: &CompiledConfig,
    ) -> bool {
        let Some(marker) = DocumentGuard::comment_marker(segment, at) else {
            return false;
        };
        let settings = &config.config.syntax;
        if !segment[end..].trim().is_empty()
            || &segment[at..end] != r"\end{document}"
            || !LoaderRun::supports_batch(&config.config)
            || !settings.commands.is_empty()
            || !settings.environment_aliases.is_empty()
            || !settings.inferred_environment_aliases.is_empty()
            || !settings.environment_alias_events.is_empty()
            || !settings.command_import_events.is_empty()
            || !settings.entry_short_verbs.is_empty()
            || !settings.verb_reader_events.is_empty()
            || self.has_short_verbs
            || mentions_short_verbs(segment)
            || self.binding_targets.contains("end")
            || self.binding_targets.contains("begin")
            || self.source.has_compactions()
            || self.protection_run.is_some()
            || !self.document_guard.permits(&self.source, segment)
        {
            return false;
        }
        let offset = self.source.len();
        let previous = self.source.trusted_raw(&self.export_index);
        let suffix = cut.preview(segment);
        let revision = self.source.revisions().preview(&suffix);
        let mut preview = self.source.raw_preview(&suffix);
        let expanded = preview.text();
        let before = self.export_index.protection_work().visited;
        let events = self.export_index.input.prepare_validated_events(
            expanded,
            &config.config,
            previous,
            revision,
        );
        let ranges = self.export_index.input.read_protection(
            expanded,
            &events,
            &config.config,
            Some(config.compiled_syntax()),
        );
        if let Some(metrics) = &mut self.metrics {
            metrics.document_comment_reads += 1;
            metrics.document_comment_visited +=
                self.export_index.protection_work().visited - before;
            metrics.document_comment_lexed += self.export_index.last_lexed_bytes();
        }
        ranges.is_ok_and(|ranges| {
            ranges
                .get(ranges.partition_point(|range| range.end <= offset + marker))
                .is_none_or(|range| range.start >= offset + end)
        })
    }
}

impl InputFrame {
    fn find_document_end(
        &mut self,
        cut: DocumentCut,
        config: &CompiledConfig,
        graph: &mut InputGraph,
    ) {
        let started = graph.metrics.as_ref().map(|_| Instant::now());
        let mut work = graph
            .metrics
            .as_ref()
            .map(|_| crate::layout::document_trace::DocumentEndWork::default());
        self.find_document_end_inner(cut, config, graph, work.as_mut());
        if let Some(mut work) = work {
            work.record_call(started.map(|started| started.elapsed()));
            if let Some(metrics) = graph.metrics.as_mut() {
                metrics.record_document_end(&work);
            }
        }
    }

    fn ready_document_ends(
        &mut self,
        checked: usize,
        limit: usize,
        work: Option<&mut crate::layout::document_trace::DocumentEndWork>,
    ) -> Vec<usize> {
        let candidate_started = work.as_ref().map(|_| Instant::now());
        let mut candidate_scan_bytes = 0;
        if self.document_end_index.is_none() {
            let new_segment = &self.file.text[checked..limit];
            // Most input files contain ordinary environment terminators. Keep
            // the cheap document-name guard before building the file-wide
            // candidate index; indexing every ordinary end command made the
            // project path slower for files that cannot contain a document end.
            if !self.file.may_contain_document_end || !new_segment.contains(r"\end") {
                // Keep enough overlap for a control word split across two
                // loader slices. Once the introducer is seen, the file index
                // handles any amount of trivia before the environment name.
                self.document_end_checked = self
                    .file
                    .text
                    .floor_char_boundary(limit.saturating_sub(r"\end".len() - 1).max(checked));
                return Vec::new();
            }
            let (index, built) = self.file.document_end_index();
            if built {
                candidate_scan_bytes = index.scan_bytes();
                debug_assert_eq!(index.candidate_count(), index.candidates().len());
            }
            self.document_end_index = Some(Arc::clone(index));
        }
        let index = self
            .document_end_index
            .as_ref()
            .expect("document-end index initialized");
        let candidates = index.candidates();
        let mut ready = Vec::new();
        self.document_end_pending
            .retain(|&(candidate, reader_end)| {
                if reader_end <= limit {
                    ready.push(candidate);
                }
                reader_end > limit
            });
        let mut reader_start = 0;
        let mut reader_end = 0;
        while self.document_end_candidate_cursor < candidates.len()
            && candidates[self.document_end_candidate_cursor].0 < limit
        {
            let candidate = self.document_end_candidate_cursor;
            self.document_end_candidate_cursor += 1;
            let (at, end) = candidates[candidate];
            if at < checked && end <= checked {
                continue;
            }
            if end < reader_start || end >= reader_end {
                reader_start = end;
                reader_end = syntax::line_end(&self.file.text, end);
            }
            if reader_end <= limit {
                ready.push(candidate);
            } else {
                self.document_end_pending.push((candidate, reader_end));
            }
        }
        // Keep a candidate pending until the complete physical line is part
        // of the executed prefix. A short verb may close after the apparent
        // terminator; lookahead beyond the loader cut cannot establish that
        // the candidate is safe to commit.
        self.document_end_checked = limit;
        if let Some(work) = work {
            work.record_candidate_scan(
                candidate_scan_bytes,
                ready.len(),
                candidate_started.map(|started| started.elapsed()),
            );
        }
        ready
    }

    fn find_document_end_inner(
        &mut self,
        cut: DocumentCut,
        config: &CompiledConfig,
        graph: &mut InputGraph,
        mut work: Option<&mut crate::layout::document_trace::DocumentEndWork>,
    ) {
        let Some(opener) = graph.preamble_end else {
            return;
        };
        let limit = cut.limit(self);
        let checked = self.document_end_checked.max(self.cursor);
        if self.file.text.get(checked..limit).is_none() {
            return;
        }
        let ready = self.ready_document_ends(checked, limit, work.as_deref_mut());
        if ready.is_empty() {
            return;
        }
        let projected = project_file_segment(
            &self.file.text[self.cursor..limit],
            self.cursor,
            self.file_endinput,
        );
        let segment = projected.as_ref();
        let candidates = self
            .document_end_index
            .as_ref()
            .expect("ready document ends require an index")
            .candidates();
        if self.cursor == 0
            && limit == self.file.text.len()
            && candidates.len() == 1
            && candidates[0].0 >= checked
            && graph.terminal_comment(segment, candidates[0], cut, config)
        {
            if let Some(work) = work {
                work.record_local_skip(1);
            }
            return;
        }
        let offset = graph.source.len();
        let mut preview = graph.source.raw_preview(segment);
        let expanded = preview.text();
        let close = if ready
            .iter()
            .any(|&candidate| candidates[candidate].0 < checked)
        {
            crate::layout::project_document_close_in(
                expanded,
                opener,
                0,
                expanded.len(),
                config,
                work,
            )
        } else {
            let indexed: Vec<_> = ready
                .into_iter()
                .map(|candidate| {
                    let (at, end) = candidates[candidate];
                    (offset + at - self.cursor, offset + end - self.cursor)
                })
                .collect();
            crate::layout::project_document_close_in_indexed(
                expanded,
                opener,
                offset + checked - self.cursor,
                &indexed,
                expanded.len(),
                config,
                work,
            )
        };
        if let Some(close) = close
            && close > offset
        {
            let local_end = self.cursor + close - offset;
            self.document_end = Some(ProjectDocumentEnd::Child(local_end));
            self.file_endinput = Some(FileStop::hard(local_end));
        }
    }

    fn finish_loader(
        &mut self,
        before: Option<LoaderCheckpoint>,
        config: &Config,
        graph: &mut InputGraph,
    ) {
        let span = self.file.candidates[self.next - 1].span.clone();
        let characters = self
            .pending
            .take()
            .filter(|pending| pending.characters != graph.characters)
            .map(|mut pending| {
                if self.character_scopes.is_none() {
                    self.character_scopes.get_or_insert_default().advance(
                        &mut pending.characters,
                        &project_file_segment(&self.file.text[..span.start], 0, self.file_endinput),
                    );
                }
                Box::new(graph.characters.clone())
            });
        let changed = characters.is_some();
        let need_readers = self.capture || changed || self.next < self.file.candidates.len();
        if need_readers
            && graph.verb_readers.is_some()
            && graph.source.ends_with('\n')
            && graph
                .last_options
                .as_ref()
                .is_some_and(|memo| memo.revision == graph.revision)
        {
            graph.remember_verb_readers(config);
        }
        graph.append_line("");
        self.cursor = span.end;
        if let Some(before) = before {
            self.commit_loader(&before, config, graph);
        }
        if need_readers {
            let active = graph
                .active_verb_readers(config)
                .filter(|bindings| {
                    !bindings.is_empty()
                        || self.local.copies
                        || self
                            .verb_reader_events
                            .iter()
                            .any(|event| event.active.is_some())
                })
                .map(<[_]>::to_vec);
            let short_verbs = graph.active_short_verbs(config);
            if active.is_some() || short_verbs.is_some() || characters.is_some() {
                self.verb_reader_events
                    .push(crate::config::VerbReaderEvent {
                        at: span.end,
                        loader: self.file.loader_at(span.start).cloned(),
                        characters,
                        active,
                        short_verbs,
                    });
            }
            if changed
                && self.document_end.is_none()
                && self.file_endinput.is_none_or(|stop| stop.at >= self.cursor)
            {
                let text = &self.file.text;
                let tail = &text[self.cursor..];
                if self.file_endinput.is_some()
                    || graph.characters.possible_sequence(tail)
                    || tail.contains(r"\endinput")
                {
                    let options = self.reader_options(config);
                    if let Ok(cut) = self
                        .loaders
                        .local
                        .borrow_mut()
                        .get_or_insert_default()
                        .read(text, text.len(), &options, None)
                    {
                        self.file_endinput =
                            cut.endinput.map(|at| FileStop::command(text, at, &options));
                    }
                }
            }
        }
    }

    fn commit_loader(
        &mut self,
        before: &LoaderCheckpoint,
        config: &Config,
        graph: &mut InputGraph,
    ) {
        let input = &self.file.candidates[self.next - 1];
        if self.capture
            && self.next < self.file.candidates.len()
            && !graph.source.has_compactions()
            && graph.snapshots.at(graph.source.len()).is_none()
            && graph
                .last_options
                .as_ref()
                .is_none_or(|memo| memo.revision != graph.revision)
        {
            let _ = graph.infer(&self.path, config);
        }
        let after = self
            .loaders
            .snapshot_before_next(&self.file, self.next, graph, config);
        let Some(after) = graph.timeline.finish(before, after) else {
            return;
        };
        self.imports.push(LoaderChange {
            at: input.span.end,
            loader: self.file.loader_at(input.span.start).cloned(),
            before: before.version,
            after,
        });
    }

    fn record_preamble(
        &self,
        root: &Path,
        config: &Config,
        graph: &mut InputGraph,
    ) -> Result<(), String> {
        let path = self.path.as_path();
        let source = self.file.text.as_str();
        let cursor = self.cursor;
        if path == root && graph.preamble_end.is_none() && source.contains("document") {
            let options = graph.infer(path, config)?;
            let parsed = if !graph.needs_preamble(root) {
                None
            } else if self.loaders.local.borrow().is_some()
                && let Some(compiled) = graph
                    .last_options
                    .as_ref()
                    .and_then(|memo| memo.compiled.as_ref())
            {
                self.loaders
                    .parse_local(&self.file, source.len(), &options, compiled)
            } else {
                graph.literal_inputs(source).ok().map(Arc::new)
            };
            graph.preamble_end = parsed
                .and_then(|parsed| parsed.document_start)
                .map(|start| graph.source.len() + start.saturating_sub(cursor));
        }
        Ok(())
    }

    fn finish(
        mut self,
        root: &Path,
        config: &Config,
        graph: &mut InputGraph,
        ready: &mut CaptureReady<'_>,
        next_sibling: bool,
    ) -> Result<bool, String> {
        self.record_preamble(root, config, graph)?;
        let path = self.path.as_path();
        let source = self.file.text.as_str();
        let cursor = self.cursor;
        if let Some(metrics) = &mut graph.metrics {
            self.loaders.record_work(metrics);
        }
        self.loaders.local.take();
        let tail = project_file_segment(&source[cursor..], cursor, self.file_endinput);
        if path != root {
            if let Some(scopes) = &mut self.character_scopes {
                scopes.finish(&mut graph.characters, &tail);
            } else {
                graph.characters.observe_file(&tail);
            }
        }
        if cursor == 0 {
            graph.observe_inputenc(&tail);
        }
        graph.resume_segments(config);
        let mut plan = graph.plan_line(&tail);
        if let Some(stop) = self.file_endinput {
            if cursor == 0
                && stop.pending
                && stop.at < stop.resume
                && FileStop::literal(source, stop.at).is_some()
            {
                graph
                    .replay
                    .stopped_leaf(path, graph.source.len(), source.len(), stop.at);
            } else {
                graph.replay.disable_segments();
            }
        } else if let Some(recorded) = graph.replay.segment(
            path,
            graph.source.len(),
            source,
            cursor..source.len(),
            None,
            plan.controls.take(),
        ) {
            plan.bindings = Some(recorded);
        }
        graph.source.offer_file(&self.file.text, cursor, &tail);
        graph.commit_line(&tail, plan);
        if self.inline_branch {
            graph.infer(path, config)?;
            graph.trace_exit(path, source.len());
            return Ok(false);
        }
        let mut stop = false;
        if !graph.files.contains_key(path) {
            // Retain the exact first-inclusion state. Incomplete file tails
            // keep lazy restoration; a later source may complete their reader.
            if self.capture || next_sibling && graph.source.len() < LARGE_PROJECT_PREFIX {
                let location = if path == root {
                    DeclarationBoundary::RootEnd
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
                        engine: memo.options.project.engine,
                        syntax: memo.options.syntax.clone(),
                        protect: memo.options.protect.clone(),
                    })
                }))
            });
            let state = FileState {
                end: graph.source.len(),
                options: options.map_or_else(OnceLock::new, OnceLock::from),
                imports: FileImports {
                    document_end: self.document_end,
                    short_verbs: self.short_verbs,
                    verb_reader_events: self.verb_reader_events,
                    entry: self.entry,
                    loaders: self.imports,
                },
            };
            if self.capture
                && (path == root
                    || !crate::source::character_reader::CharacterState::may_change_reading(source))
                && memo.is_some_and(|memo| memo.reuse.can_publish())
                && let Some(options) = state.options.get()
            {
                stop = ready(path, options, state.imports.view(&graph.timeline.versions));
            }
            graph.files.insert(path.to_owned(), state);
        } else if let Some(previous) = graph.files.get_mut(path) {
            previous
                .imports
                .merge_character_entries(source, &self.verb_reader_events);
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
        mut probe: Option<&mut declared::PathProbe>,
    ) -> Result<Vec<PathBuf>, String> {
        if command == "standaloneconfig" {
            return Ok(Vec::new());
        }
        if command == "InputIfFileExists" {
            return Ok(self
                .probe_path(names, input, root, true, probe)?
                .into_iter()
                .collect());
        }
        if command == "includestandalone" {
            return Ok(self
                .probe_path(&format!("{names}.tex"), input, root, false, probe)?
                .into_iter()
                .collect());
        }
        let file = matches!(command, "input" | "include");
        if command == "LoadLetterOption" {
            return Ok(self
                .probe_path(names, input, root, false, probe)?
                .into_iter()
                .collect());
        }
        // TeX reads a comma in an existing filename literally. When no such
        // file exists, retain per-member lookup for configured input lists.
        if file
            && names.contains(',')
            && let Some(path) = self.probe_path(names, input, root, true, probe.as_deref_mut())?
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
                && let Some(path) =
                    self.probe_path(name, input, root, file, probe.as_deref_mut())?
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
        self.probe_path(name, input, root, tex_input, None)
    }

    fn probe_path(
        &mut self,
        name: &str,
        input: &Path,
        root: &Path,
        tex_input: bool,
        mut probe: Option<&mut declared::PathProbe>,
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
                    Some(candidate.clone())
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
                        .insert(candidate.clone(), result.clone());
                    result
                };
                if let Some(probe) = probe.as_deref_mut() {
                    probe.observe(&candidate, result.as_deref());
                }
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
        let mut reader = Cow::Borrowed(&config.config);
        if reader.project.engine != graph.source.engine
            && graph.source.engine != EngineProfile::Auto
            && graph
                .files
                .get(path)
                .is_none_or(|file| file.options.get().is_none())
        {
            reader.to_mut().project.engine = graph.source.engine;
        }
        let config = if let Some(file) = graph.files.get(path) {
            let options = file.semantics(path, graph, &reader)?;
            self.compiled_states.resolve(
                config,
                options,
                Some(file.imports.view(&graph.versions)),
            )?
        } else {
            let options = graph.preamble_semantics(path, source, &reader)?;
            self.compiled_states
                .resolve(config, &Arc::new(options), None)?
        };
        Ok(PreparedSource {
            config,
            input_graph: self.input_graph(),
        })
    }
}

impl FileState {
    fn semantics(
        &self,
        path: &Path,
        graph: &PreparedGraph,
        config: &Config,
    ) -> Result<&Arc<ProjectSemanticState>, String> {
        if let Some(saved) = self.options.get() {
            return Ok(saved);
        }
        let mut readers = graph
            .readers
            .lock()
            .map_err(|_| format!("{}: project declaration index poisoned", path.display()))?;
        if let Some(saved) = self.options.get() {
            return Ok(saved);
        }
        let remaining = *readers.remaining.get_or_insert_with(|| {
            graph
                .files
                .values()
                .filter(|file| file.options.get().is_none())
                .count()
        });
        let source = &graph.source;
        let count = source
            .compacted
            .partition_point(|entry| entry.source.end <= self.end);
        let canonical = source
            .compacted
            .get(count)
            .is_none_or(|entry| self.end <= entry.source.start);
        let mut result = if remaining > 1 || readers.cursor.is_some() {
            let cursor = readers.cursor.get_or_insert_default();
            if canonical {
                cursor.read(source, self.end, config, false)
            } else {
                syntax::infer_declaration_config(
                    &source.prepared_prefix(self.end, &mut cursor.prefix),
                    config,
                )
            }
        } else {
            syntax::infer_declaration_config(
                &source.prepared_prefix(self.end, &mut PrefixBuffer::default()),
                config,
            )
        };
        if remaining <= 1 || result.is_err() {
            readers.cursor = None;
        }
        if result.is_err() && count != 0 {
            result = readers
                .raw
                .get_or_insert_default()
                .read(source, self.end, config, true);
        }
        if remaining <= 1 || result.is_err() {
            readers.raw = None;
        }
        let options =
            result.map_err(|error| format!("{}: project declarations: {error}", path.display()))?;
        readers.remaining = Some(remaining.saturating_sub(1));
        let saved = self.options.get_or_init(|| Arc::new(options.into()));
        drop(readers);
        Ok(saved)
    }
}

impl PreparedGraph {
    fn wrapper_revision(&self) -> SourceRevision {
        self.fingerprint.map_or_else(
            || SourceRevision::new(&self.source),
            |digest| SourceRevision {
                end: self.source.len(),
                digest,
            },
        )
    }

    fn preamble_semantics(
        &self,
        path: &Path,
        source: &str,
        config: &Config,
    ) -> Result<ProjectSemanticState, String> {
        // A not-yet-included chapter can use the explicit root's
        // preamble without importing unrelated chapters.
        let end = self.preamble_end.unwrap_or(self.source.len());
        let readers = self
            .preamble_readers
            .get_or_init(|| PreambleReaders::build(self, config, end));
        let alternate;
        let readers = if readers.settings.matches(config) {
            readers
        } else {
            alternate = PreambleReaders::build(self, config, end);
            &alternate
        };
        let mut index = readers.declarations.clone();
        index.offer_prefix(index.published_revision());
        let mut declarations = readers
            .buffer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .unwrap_or_else(|| self.preamble_text(end, source.len()));
        let result = {
            let mut branch = SourceSegments::new(&mut declarations, source);
            syntax::infer_declaration_config_indexed(branch.text(), config, &mut index)
        };
        if declarations.capacity() <= declarations.len().saturating_mul(2).max(64 * 1024)
            && let Ok(mut slot) = readers.buffer.lock()
            && slot.is_none()
        {
            *slot = Some(declarations);
        }
        let (mut options, _, _) =
            result.map_err(|error| format!("{}: project declarations: {error}", path.display()))?;
        if let Some(active) = readers
            .wrapper_verbs(path, &self.source, config)
            .or_else(|| readers.initial.clone())
        {
            options.syntax.entry_short_verbs = active;
        }
        Ok(options.into())
    }

    fn preamble_text(&self, end: usize, extra: usize) -> String {
        let mut text = String::with_capacity(end + 1 + extra);
        self.source.full.visit(0..end, |part| text.push_str(part));
        text.push('\n');
        text
    }
}

struct WrapperPoint {
    end: usize,
    active: OnceLock<Option<Vec<char>>>,
}

struct PreambleReaders {
    declarations: syntax::DeclarationIndex,
    buffer: Mutex<Option<String>>,
    settings: crate::source::dependencies::ReaderSettings,
    initial: Option<Vec<char>>,
    wrappers: HashMap<PathBuf, usize>,
    points: Vec<WrapperPoint>,
    cursor: Mutex<Option<Box<LiteralSeries>>>,
}

impl PreambleReaders {
    fn build(graph: &PreparedGraph, config: &Config, end: usize) -> Box<Self> {
        let text = graph.preamble_text(end, 0);
        let mut declarations = syntax::DeclarationIndex::default();
        if syntax::infer_declaration_config_indexed(&text, config, &mut declarations).is_err() {
            declarations = syntax::DeclarationIndex::default();
        }
        let prefix = &text[..end];
        let mut reader = crate::source_model::ProjectReadIndex::default();
        let revision = SourceRevision::new(prefix);
        let options = macro_protected_config(config);
        let initial = reader
            .read_literal(prefix, &options, None, None, revision)
            .ok()
            .map(|batch| batch.output.active.short_verbs.clone());
        let mut wrappers = HashMap::new();
        if graph.preamble_end.is_some() && graph.source.mentions_short_verbs() {
            let _ = wrapper_chapter_calls(graph, &options, &mut wrappers, &mut reader, revision);
        }
        let mut ends = wrappers.values().copied().collect::<Vec<_>>();
        ends.sort_unstable();
        ends.dedup();
        let points = ends
            .into_iter()
            .map(|end| WrapperPoint {
                end,
                active: OnceLock::new(),
            })
            .collect();
        Box::new(Self {
            declarations,
            buffer: Mutex::new(Some(text)),
            settings: config.into(),
            initial,
            wrappers,
            points,
            cursor: Mutex::default(),
        })
    }

    fn wrapper_verbs(&self, path: &Path, tape: &SourceTape, config: &Config) -> Option<Vec<char>> {
        let end = *self.wrappers.get(path)?;
        let selected = self
            .points
            .binary_search_by_key(&end, |point| point.end)
            .ok()?;
        let output = &self.points[selected].active;
        if let Some(active) = output.get() {
            return active.clone();
        }
        let mut cursor = self
            .cursor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let first = self
            .points
            .partition_point(|point| point.active.get().is_some());
        if first <= selected {
            let reader = cursor.get_or_insert_default();
            let options = macro_protected_config(config);
            for point in &self.points[first..=selected] {
                let prefix = tape.slice(0..point.end)?;
                let active = reader
                    .read(&prefix, &options, None, |output| {
                        output.active.short_verbs.clone()
                    })
                    .ok();
                let _ = point.active.set(active);
            }
            if selected + 1 == self.points.len() {
                *cursor = None;
            }
        }
        drop(cursor);
        output.get()?.clone()
    }
}

fn standalone_chapter_call(source: &str, span: &Range<usize>) -> bool {
    source[..span.start]
        .rsplit_once('\n')
        .map_or(&source[..span.start], |(_, line)| line)
        .trim()
        .is_empty()
        && source[span.end..]
            .lines()
            .next()
            .unwrap_or_default()
            .split('%')
            .next()
            .unwrap_or_default()
            .trim()
            .is_empty()
}

// Resolve a document-level call whose entire replacement is one file loader.
// A filename operand may contain zero-argument macros with literal replacements.
fn wrapper_chapter_calls(
    graph: &PreparedGraph,
    config: &Config,
    wrappers: &mut HashMap<PathBuf, usize>,
    reader: &mut crate::source_model::ProjectReadIndex,
    previous: SourceRevision,
) -> Option<()> {
    let body = graph.preamble_end?;
    let source = &*graph.source;
    let revision = graph.wrapper_revision();
    let batch = reader
        .read_literal(source, config, None, Some(previous), revision)
        .ok()?;
    let tokens = batch.tokens();
    let model = crate::source_model::SourceModel::segment_semantics(
        source,
        config,
        &batch.output.ranges,
        &tokens,
    );
    let mut declarations = HashMap::<&str, Vec<_>>::new();
    for declaration in &model.declarations {
        declarations
            .entry(&declaration.name)
            .or_default()
            .push(declaration);
    }
    let mut group_depth = 0usize;
    for token in &tokens[tokens.partition_point(|token| token.span.start < body)..] {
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
            || !standalone_chapter_call(source, &token.span)
            || model
                .conditionals
                .iter()
                .any(|condition| condition.span.contains(&at))
        {
            continue;
        }
        let replacement = |name: &str| {
            let declaration = declarations
                .get(name)?
                .iter()
                .rev()
                .find(|d| d.span.start < at)?;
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
        let mut operand = loader.operand(text);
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
        for target in [candidate.with_added_extension("tex"), candidate] {
            wrappers
                .entry(absolute(&target, Path::new("")))
                .or_insert(at);
        }
    }
    Some(())
}

fn may_copy_verb(source: &str) -> bool {
    source.contains("verb")
        && source.match_indices('\\').any(|(at, _)| {
            let Some((name, end)) = syntax::command_at(source, at) else {
                return false;
            };
            if name == "let" {
                return syntax::let_declaration_end(source, name, end)
                    .is_some_and(|finish| source[end..finish].ends_with(r"\verb"));
            }
            syntax::command_copy(source, name, end).is_some_and(|(_, value, _, _)| value == "verb")
        })
}

fn mentions_short_verbs(source: &str) -> bool {
    source.contains("ShortVerb") || source.contains("ShortInline")
}

fn root_marker(source: &str, config: &CompiledConfig) -> Result<Option<String>, String> {
    static ROOT: OnceLock<regex::Regex> = OnceLock::new();
    let compile = || {
        regex::Regex::new(r"(?im)^[\t \u{feff}]*%[\t ]*![\t ]*TEX[\t ]+root[\t ]*=[\t ]*([^\r\n]*)")
            .expect("valid root comment pattern")
    };
    let regex = ROOT.get_or_init(compile);
    let mut reader = LiteralSeries::default();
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
        let Ok(visible) = reader.read(prefix, &options, Some(compiled), |output| {
            !syntax::is_protected(percent, &output.ranges)
        }) else {
            continue;
        };
        if !visible {
            continue;
        }
        let revision = reader.index.revision().expect("successful marker read");
        let batch = reader
            .index
            .literal_batch(prefix, revision, &options)
            .expect("marker read retains its literal events");
        let ranges = &batch.output.ranges;
        let mut depth = 0usize;
        let mut environments = 0usize;
        let mut real_comment = false;
        let tokens = batch.tokens();
        syntax::visit_project_tokens(
            prefix,
            &options,
            compiled,
            ranges,
            Some(&tokens),
            |_| true,
            |kind, span| {
                match kind {
                    TokenKind::OpenBrace | TokenKind::OpenBracket => depth += 1,
                    TokenKind::CloseBrace | TokenKind::CloseBracket => {
                        depth = depth.saturating_sub(1);
                    }
                    TokenKind::BeginEnvironment => environments += 1,
                    TokenKind::EndEnvironment => environments = environments.saturating_sub(1),
                    TokenKind::Comment if span.start == percent => {
                        real_comment = depth == 0 && environments == 0;
                    }
                    _ => (),
                }
                true
            },
        )
        .map_err(|error| error.to_string())?;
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
    if config.code.macro_bodies.protected() {
        Cow::Borrowed(config)
    } else {
        let mut options = config.clone();
        options.code.macro_bodies = MacroMode::Preserve;
        Cow::Owned(options)
    }
}

fn literal_inputs_with_syntax(
    source: &str,
    config: &Config,
    compiled: &syntax::CompiledSyntax,
) -> Result<ParsedInputs, String> {
    let options = macro_protected_config(config);
    read_loader_segment(source, &options, compiled, None)
}

fn read_loader_segment(
    source: &str,
    options: &Config,
    compiled: &syntax::CompiledSyntax,
    returned: Option<(usize, &LoaderCarry, Option<usize>)>,
) -> Result<ParsedInputs, String> {
    let mut reader = crate::source_model::ProjectReadIndex::default();
    let revision = SourceRevision::new(source);
    let batch = reader
        .read_literal(source, options, Some(compiled), None, revision)
        .map_err(|error| error.to_string())?;
    let tokens = batch.tokens();
    parse_loader_tokens(
        source,
        options,
        compiled,
        (&batch.output.ranges, Some(&tokens)),
        returned,
    )
}

fn loader_document_boundary(source: &str, offset: usize) -> bool {
    let (_, end) = syntax::command_at(source, offset).expect("environment command");
    let start = trivia_end(source, end);
    syntax::balanced_end(source, start, b'{', b'}')
        .is_some_and(|end| source[start + 1..end - 1].trim() == "document")
}

fn literal_inputs_from_ranges(
    source: &str,
    options: &Config,
    compiled: &syntax::CompiledSyntax,
    protected: &[Range<usize>],
    returned: Option<(usize, &LoaderCarry, Option<usize>)>,
) -> Result<ParsedInputs, String> {
    parse_loader_tokens(source, options, compiled, (protected, None), returned)
}

type LoaderTokens<'a> = (
    &'a [Range<usize>],
    Option<&'a [crate::lexical_index::SourceToken]>,
);

fn parse_loader_tokens(
    source: &str,
    options: &Config,
    compiled: &syntax::CompiledSyntax,
    protected: LoaderTokens<'_>,
    returned: Option<(usize, &LoaderCarry, Option<usize>)>,
) -> Result<ParsedInputs, String> {
    let mut parsed = ParsedInputs::default();
    let mut state = LoaderWalk::default();
    state.advance(
        source,
        0,
        (options, compiled, None),
        protected,
        returned,
        &mut parsed,
    )?;
    parsed.carry.conditions = state.conditions.finish();
    Ok(parsed)
}

#[derive(Default)]
struct LoaderWalk {
    inactive_after: Option<usize>,
    depth: usize,
    environments: usize,
    conditions: syntax::LoaderBranches,
}

impl LoaderWalk {
    fn newly_masked_tail(
        &self,
        source: &str,
        prefix: &ReadPrefix,
        ranges: &[Range<usize>],
    ) -> bool {
        let Some(mask) = ranges.get(prefix.ranges.len()) else {
            return false;
        };
        if self.inactive_after != Some(mask.start)
            || mask.start >= prefix.end
            || mask.end < prefix.end
            || ranges.get(..prefix.ranges.len()) != Some(prefix.ranges.as_slice())
        {
            return false;
        }
        let mut tail = source[mask.start..prefix.end].trim_start();
        while !tail.is_empty() {
            let Some(input) = input_at(tail, 0) else {
                return false;
            };
            let Some((command, _)) = syntax::command_at(tail, 0) else {
                return false;
            };
            if !input.plain_file(tail, command) {
                return false;
            }
            tail = tail[input.span.end..].trim_start();
        }
        true
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Loader visibility, scope depth and returned operands share a single ordered token walk."
    )]
    fn advance(
        &mut self,
        source: &str,
        start: usize,
        (options, compiled, mut proof): (&Config, &syntax::CompiledSyntax, Option<LoaderProof<'_>>),
        (protected, tokens): LoaderTokens<'_>,
        mut returned: Option<(usize, &LoaderCarry, Option<usize>)>,
        parsed: &mut ParsedInputs,
    ) -> Result<bool, String> {
        let Self {
            depth,
            environments,
            conditions,
            inactive_after,
        } = self;
        parsed.protected_end = protected.last().map_or(0, |range| range.end);
        let mut skip_until = start;
        let shifted;
        let ranges = if start == 0 {
            protected
        } else {
            let next = protected.partition_point(|range| range.end <= start);
            shifted = protected[next..]
                .iter()
                .map(|range| range.start.saturating_sub(start)..range.end - start)
                .collect::<Vec<_>>();
            &shifted
        };
        syntax::visit_project_tokens(
            &source[start..],
            options,
            compiled,
            ranges,
            tokens,
            |token| {
                if let Some(check) = &mut proof
                    && !check.observe(token, options)
                {
                    proof = None;
                    return start == 0;
                }
                true
            },
            |kind, span| {
                let span = span.start + start..span.end + start;
                if let Some((at, carry, message_end)) = returned
                    && span.start >= at
                {
                    returned = None;
                    conditions.restore(&carry.conditions);
                    if let Some(finish) = carry.resume(source, at, message_end) {
                        skip_until = finish;
                    }
                }
                if span.start < skip_until {
                    return true;
                }
                match kind {
                    TokenKind::OpenBrace | TokenKind::OpenBracket => *depth += 1,
                    TokenKind::CloseBrace | TokenKind::CloseBracket => {
                        *depth = depth.saturating_sub(1);
                    }
                    TokenKind::BeginEnvironment | TokenKind::EndEnvironment => {
                        if loader_document_boundary(source, span.start) {
                            if kind == TokenKind::BeginEnvironment
                                && *depth == 0
                                && conditions.visible()
                            {
                                parsed.document_start.get_or_insert(span.start);
                            }
                        } else if kind == TokenKind::BeginEnvironment {
                            *environments += 1;
                        } else {
                            *environments = environments.saturating_sub(1);
                        }
                    }
                    TokenKind::Command => {
                        let Some((command, end)) = syntax::command_at(source, span.start) else {
                            return true;
                        };
                        match command {
                            "begingroup" | "bgroup" => *depth += 1,
                            "endgroup" | "egroup" => *depth = depth.saturating_sub(1),
                            _ => conditions.observe(source, command, end, options),
                        }
                        if matches!(command, "else" | "iffalse") && !conditions.visible() {
                            *inactive_after = Some(end);
                        } else if conditions.visible() {
                            *inactive_after = None;
                        }
                        if syntax::reads_single_token(command) {
                            parsed.carry.operand = trivia_end(source, end) == source.len();
                            return true;
                        }
                        if let Some(tail) = syntax::MessageTail::pending(source, command, end) {
                            parsed.carry.message = Some(tail);
                            return false;
                        }
                        if !conditions.visible()
                            || !project_command(command)
                            || options.syntax.commands.contains_key(command)
                        {
                            return true;
                        }
                        if let Some(input) = input_at(source, span.start) {
                            if command == "documentclass"
                                && *depth == 0
                                && *environments == 0
                                && parsed.document_start.is_none()
                            {
                                parsed.document_class.get_or_insert_with(|| {
                                    if input.name(source, command) == "standalone.cls" {
                                        DocumentClass::Standalone
                                    } else {
                                        DocumentClass::Other
                                    }
                                });
                            }
                            skip_until = input.span.end;
                            if conditions.inherited() > 0 {
                                parsed
                                    .inherited
                                    .push((input.span.start, conditions.inherited()));
                            }
                            parsed.inputs.push(input);
                        }
                    }
                    _ => (),
                }
                true
            },
        )
        .map(|complete| complete && proof.is_some())
        .map_err(|error| error.to_string())
    }
}

fn input_candidates(source: &str) -> impl Iterator<Item = Input> + '_ {
    let mut read_through = 0;
    memchr::memchr_iter(b'\\', source.as_bytes()).filter_map(move |start| {
        let rest = &source[start + 1..];
        let candidate = match rest.as_bytes().first() {
            Some(b'i') => rest.starts_with("input") || rest.starts_with("include"),
            Some(b'I') => rest.starts_with("InputIfFileExists"),
            Some(b'd') => rest.starts_with("documentclass"),
            Some(b'L') => rest.starts_with("LoadClass") || rest.starts_with("LoadLetterOption"),
            Some(b'u') => rest.starts_with("usepackage"),
            Some(b's') => rest.starts_with("standaloneconfig"),
            Some(b'R') => rest.starts_with("RequirePackage"),
            Some(b't' | b'w' | b'P' | b'C' | b'G' | b'm') if start >= read_through => {
                if let Some((name, end)) = syntax::command_at(source, start)
                    && let Some(arguments) = syntax::message_data_arguments(source, name, end)
                    && let Some(last) = arguments.last()
                {
                    read_through = last.end;
                }
                false
            }
            _ => false,
        };
        if !candidate {
            return None;
        }
        let mut input = input_at(source, start)?;
        input.read_through = input.span.end.max(read_through);
        Some(input)
    })
}

pub fn parallel_prefixes(source: &str) -> bool {
    input_candidates(source).nth(7).is_some()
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
    let finish = if source.as_bytes().get(argument) == Some(&b'{') {
        syntax::balanced_end(source, argument, b'{', b'}')?
    } else if command == "input" && source.as_bytes().get(argument) == Some(&b'\\') {
        syntax::command_at(source, argument)?.1
    } else if command == "input" {
        source[argument..]
            .find(|character: char| character.is_whitespace() || "\\{}%".contains(character))
            .map_or(source.len(), |offset| argument + offset)
    } else {
        return None;
    };
    let end = if command == "InputIfFileExists" {
        syntax::arguments::braced_reader_end(source, finish, "mm")?
    } else {
        finish
    };
    let input = Input {
        argument: argument..finish,
        read_through: end,
        span: start..end,
    };
    let name = input.operand(source);
    (command == "standaloneconfig"
        || !name.is_empty()
            && !name.contains(['{', '}', '%', '#'])
            && (matches!(command, "input" | "include") || !name.contains('\\')))
    .then_some(input)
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
