use super::{
    Config, ImportSource, Input, LoaderPosition, ProjectContext, Sources, StoredSource, syntax,
};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

const MAX_TAPE: usize = 4 * 1024 * 1024;
const MAX_SCAN: usize = 24 * 1024 * 1024;
const LIVE_CUTS: usize = 8;

// A lookup pins its published checkpoint while the main traversal may retire
// the slot. Workers computing a retired value finish against their local Arc.
struct Checkpoint<T>(Mutex<Option<Arc<OnceLock<T>>>>);

impl<T: Clone> Checkpoint<T> {
    const fn new() -> Self {
        Self(Mutex::new(None))
    }

    fn get(&self) -> Option<T> {
        self.0.lock().ok()?.as_ref()?.get().cloned()
    }

    fn load(&self, first: &AtomicUsize, end: usize, build: impl FnOnce() -> T) -> Option<T> {
        let cell = {
            let mut slot = self.0.lock().ok()?;
            if end < first.load(Ordering::Acquire) {
                return None;
            }
            Arc::clone(slot.get_or_insert_with(Default::default))
        };
        Some(cell.get_or_init(build).clone())
    }

    fn retire(&self) {
        if let Ok(mut slot) = self.0.lock() {
            slot.take();
        }
    }
}

struct Cut {
    end: usize,
    prefetch: bool,
    infer: bool,
    // Very short plans fit entirely in one window and can lend their ranges.
    fixed_ranges: OnceLock<Option<Arc<Vec<Range<usize>>>>>,
    ranges: Checkpoint<Option<Arc<Vec<Range<usize>>>>>,
    inference: Checkpoint<Option<Arc<PredictionState>>>,
    exports: Checkpoint<Arc<super::DeclarationSnapshot>>,
}

struct LoaderProbe {
    file: Arc<ImportSource>,
    span: Range<usize>,
    result: Checkpoint<LoaderPrediction>,
}

#[derive(Clone)]
pub(super) struct LoaderPrediction {
    options: Arc<Config>,
    pub(super) position: Option<LoaderPosition>,
}

pub(super) struct PredictionState {
    pub(super) options: Arc<Config>,
    pub(super) independent: bool,
    pub(super) boundary: syntax::DeclarationReuseBoundary,
    pub(super) reader: syntax::DeclarationIndex,
    pub(super) exports: Option<Arc<super::DeclarationSnapshot>>,
}

impl PredictionState {
    pub(super) fn options(&self, base: &Config, keep_aliases: bool) -> Arc<Config> {
        let mut options = Arc::clone(&self.options);
        if !keep_aliases
            && options.syntax.inferred_environment_aliases
                != base.syntax.inferred_environment_aliases
        {
            Arc::make_mut(&mut options)
                .syntax
                .inferred_environment_aliases
                .clone_from(&base.syntax.inferred_environment_aliases);
        }
        options
    }
}

pub(super) struct ProtectionRun {
    tape: syntax::ProtectionTape,
    cuts: Vec<Cut>,
    config: Config,
    compiled: Option<syntax::CompiledSyntax>,
    cancelled: AtomicBool,
    first_end: AtomicUsize,
    scheduled_through: AtomicUsize,
    scanned_cuts: AtomicUsize,
    scanned_bytes: AtomicUsize,
    loaders: HashMap<usize, LoaderProbe>,
}

impl ProtectionRun {
    pub(super) fn predict(
        path: &Path,
        file: &Arc<ImportSource>,
        selected: &HashSet<PathBuf>,
        config: &Config,
        context: &mut ProjectContext,
    ) -> Option<Arc<Self>> {
        if file.candidates.len() < 8 || file.text.len() > MAX_TAPE {
            return None;
        }
        let compiled = syntax::compile(&config.syntax).ok()?;
        let mut plan = Prediction {
            root: path,
            selected,
            config,
            compiled: &compiled,
            context,
            active: HashSet::new(),
            tape: String::new(),
            cuts: Vec::new(),
            visits: 0,
            loaders: HashMap::new(),
        };
        plan.visit(path, file)?;
        let Prediction {
            tape,
            mut cuts,
            loaders,
            ..
        } = plan;
        cuts.sort_unstable_by_key(|cut| (cut.end, cut.work));
        cuts.dedup_by_key(|cut| cut.end);
        let mut scan = 0;
        (cuts.len() >= 5).then(|| {
            Arc::new(Self {
                tape: syntax::ProtectionTape::new(tape),
                cuts: cuts
                    .into_iter()
                    .map(|PlannedCut { end, work }| {
                        let prefetch = work != CutWork::OnDemand;
                        if prefetch {
                            scan += end;
                        }
                        Cut {
                            end,
                            prefetch: prefetch && scan <= MAX_SCAN,
                            infer: work == CutWork::Infer,
                            fixed_ranges: OnceLock::new(),
                            ranges: Checkpoint::new(),
                            inference: Checkpoint::new(),
                            exports: Checkpoint::new(),
                        }
                    })
                    .collect(),
                config: config.clone(),
                compiled: Some(compiled),
                cancelled: AtomicBool::new(false),
                first_end: AtomicUsize::new(0),
                scheduled_through: AtomicUsize::new(LIVE_CUTS),
                scanned_cuts: AtomicUsize::new(0),
                scanned_bytes: AtomicUsize::new(0),
                loaders,
            })
        })
    }

    pub(super) fn from_cached_leaves(
        prefix: &str,
        parent: &ImportSource,
        mut cursor: usize,
        inputs: &[Input],
        path: &Path,
        sources: &Sources,
        config: &Config,
    ) -> Option<Arc<Self>> {
        if prefix.len() > MAX_TAPE || inputs.len() < 3 {
            return None;
        }
        let directory = path.parent()?;
        let mut tape = String::new();
        let mut cuts = Vec::new();
        let mut scan = 0;
        let parent_endinput = syntax::file_endinput(&parent.text, config).ok().flatten();
        for input in inputs
            .iter()
            .take(16)
            .take_while(|input| parent_endinput.is_none_or(|endinput| input.span.start < endinput))
        {
            if !input
                .name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_./".contains(&byte))
            {
                break;
            }
            let mut child = directory.join(&input.name);
            let (command, _) = syntax::command_at(&parent.text, input.span.start)?;
            if matches!(command, "input" | "include")
                && child.extension().is_none_or(|ext| ext != "tex")
            {
                child = child.with_added_extension("tex");
            }
            let file = sources.files.lock().ok()?.get(&child).cloned();
            let Some(Ok(StoredSource::Decoded(leaf))) = file.as_deref().and_then(|file| file.get())
            else {
                break;
            };
            let segment = parent.text.get(cursor..input.span.end)?;
            let start = if cuts.is_empty() {
                prefix.len()
            } else {
                tape.len()
            };
            let leaf_endinput = syntax::file_endinput(&leaf.text, config).ok().flatten();
            let end = start
                .checked_add(segment.len())?
                .checked_add(leaf.text.len())?
                .checked_add(3)?;
            if end > MAX_TAPE
                || scan + end > MAX_SCAN
                || super::input_candidates(&leaf.text)
                    .any(|input| leaf_endinput.is_none_or(|endinput| input.span.start < endinput))
            {
                break;
            }
            if cuts.is_empty() {
                tape.push_str(prefix);
            }
            tape.push_str(&super::project_file_segment(
                segment,
                cursor,
                parent_endinput,
            ));
            tape.push('\n');
            tape.push_str(&super::project_file_segment(&leaf.text, 0, leaf_endinput));
            tape.push_str("\n\n");
            cuts.push(Cut {
                end,
                prefetch: true,
                infer: false,
                fixed_ranges: OnceLock::new(),
                ranges: Checkpoint::new(),
                inference: Checkpoint::new(),
                exports: Checkpoint::new(),
            });
            scan += end;
            cursor = input.span.end;
        }
        (cuts.len() >= 3).then(|| {
            Arc::new(Self {
                tape: syntax::ProtectionTape::new(tape),
                cuts,
                compiled: syntax::compile(&config.syntax).ok(),
                config: config.clone(),
                cancelled: AtomicBool::new(false),
                first_end: AtomicUsize::new(0),
                scheduled_through: AtomicUsize::new(LIVE_CUTS),
                scanned_cuts: AtomicUsize::new(0),
                scanned_bytes: AtomicUsize::new(0),
                loaders: HashMap::new(),
            })
        })
    }

    pub(super) fn advance(&self, end: usize) {
        let old = self.first_end.fetch_max(end, Ordering::AcqRel);
        if old >= end {
            return;
        }
        let start = self.cuts.partition_point(|cut| cut.end < old);
        let finish = self.cuts.partition_point(|cut| cut.end < end);
        for cut in &self.cuts[start..finish] {
            cut.ranges.retire();
            cut.inference.retire();
            cut.exports.retire();
            if let Some(loader) = self.loaders.get(&cut.end) {
                loader.result.retire();
            }
        }
    }

    fn in_window(&self, cut: &Cut) -> bool {
        let floor = self.first_end.load(Ordering::Acquire);
        let first = self.cuts.partition_point(|cut| cut.end < floor);
        cut.end >= floor
            && self
                .cuts
                .get(first + LIVE_CUTS)
                .is_none_or(|limit| cut.end < limit.end)
    }

    fn scan_ranges(&self, cut: &Cut) -> Option<Arc<Vec<Range<usize>>>> {
        self.scanned_cuts.fetch_add(1, Ordering::Relaxed);
        self.scanned_bytes.fetch_add(cut.end, Ordering::Relaxed);
        std::panic::catch_unwind(|| {
            self.tape
                .ranges(cut.end, &self.config, self.compiled.as_ref())
        })
        .ok()??
        .ok()
        .map(Arc::new)
    }

    fn ranges(&self, cut: &Cut) -> Option<Arc<Vec<Range<usize>>>> {
        if !self.in_window(cut) {
            return None;
        }
        if self.cuts.len() <= LIVE_CUTS {
            return cut
                .fixed_ranges
                .get_or_init(|| self.scan_ranges(cut))
                .clone();
        }
        cut.ranges
            .load(&self.first_end, cut.end, || self.scan_ranges(cut))?
    }

    pub(super) fn at(&self, source: &str) -> Option<&[Range<usize>]> {
        if self.cuts.len() > LIVE_CUTS {
            return None;
        }
        let cut = self.cut_at(source)?;
        Some(
            cut.fixed_ranges
                .get_or_init(|| self.scan_ranges(cut))
                .as_ref()?
                .as_slice(),
        )
    }

    pub(super) fn shared_at(&self, source: &str) -> Option<Arc<Vec<Range<usize>>>> {
        self.ranges(self.cut_at(source)?)
    }

    fn cut_at(&self, source: &str) -> Option<&Cut> {
        if self.cancelled.load(Ordering::Relaxed) {
            return None;
        }
        let index = self
            .cuts
            .binary_search_by_key(&source.len(), |cut| cut.end)
            .ok()?;
        if self.tape.prefix(source.len()) != Some(source) {
            self.cancel();
            return None;
        }
        self.in_window(&self.cuts[index])
            .then_some(&self.cuts[index])
    }

    pub(super) fn inference(&self, source: &str) -> Option<Arc<PredictionState>> {
        let cut = self.cut_at(source)?;
        if !cut.infer || !cut.prefetch {
            return None;
        }
        if self.dense() {
            return cut.inference.get()?;
        }
        cut.inference.load(&self.first_end, cut.end, || {
            self.read_state(
                cut,
                &mut syntax::DeclarationIndex::default(),
                &mut crate::source_model::ProjectExportIndex::default(),
            )
        })?
    }

    pub(super) fn infer_at(
        &self,
        source: &str,
        reader: &syntax::DeclarationIndex,
        exports: &mut crate::source_model::ProjectExportIndex,
    ) -> Option<Arc<PredictionState>> {
        let cut = self.cut_at(source)?;
        if !cut.infer || !cut.prefetch {
            return None;
        }
        cut.inference.load(&self.first_end, cut.end, || {
            self.read_state(cut, &mut reader.clone(), exports)
        })?
    }

    pub(super) fn suffix_state(
        &self,
        source: &str,
        suffix: &str,
        newline: bool,
    ) -> Option<Arc<PredictionState>> {
        let length = source
            .len()
            .checked_add(suffix.len())?
            .checked_add(usize::from(newline))?;
        let index = self
            .cuts
            .binary_search_by_key(&length, |cut| cut.end)
            .ok()?;
        if self.cancelled.load(Ordering::Relaxed) {
            return None;
        }
        let state = self.cuts[index].inference.get()??;
        let text = self.tape.prefix(length)?;
        let text = if newline {
            text.strip_suffix('\n')?
        } else {
            text
        };
        (text.strip_prefix(source) == Some(suffix)).then_some(state)
    }

    fn read_state(
        &self,
        cut: &Cut,
        reader: &mut syntax::DeclarationIndex,
        exports: &mut crate::source_model::ProjectExportIndex,
    ) -> Option<Arc<PredictionState>> {
        let ranges = self.ranges(cut)?;
        let source = self.tape.prefix(cut.end)?;
        reader.supply_protection(source, &self.config, ranges);
        let mut snapshot = None;
        let (options, independent, boundary) = reader
            .infer_with_export_index(source, &self.config, exports, &mut snapshot)
            .ok()?;
        Some(Arc::new(PredictionState {
            options: Arc::new(options),
            independent,
            boundary,
            reader: reader.clone(),
            exports: snapshot.map(Arc::new),
        }))
    }

    pub(super) fn exports(
        &self,
        source: &str,
        reader: &syntax::DeclarationIndex,
        exports: &mut crate::source_model::ProjectExportIndex,
    ) -> Option<Arc<super::DeclarationSnapshot>> {
        let cut = self.cut_at(source)?;
        if cut.infer && cut.prefetch {
            return self.infer_at(source, reader, exports)?.exports.clone();
        }
        let ranges = self.ranges(cut)?;
        cut.exports.load(&self.first_end, cut.end, || {
            Arc::new(exports.snapshot(source, &self.config, Some(&ranges)))
        })
    }

    pub(super) fn loader(
        &self,
        end: usize,
        file: &Arc<ImportSource>,
        input: &Input,
        options: &Config,
    ) -> Option<LoaderPrediction> {
        let probe = self.loaders.get(&end)?;
        let result = probe.result.get()?;
        (Arc::ptr_eq(file, &probe.file)
            && probe.span == input.span
            && result.options.syntax == options.syntax
            && result.options.protect == options.protect)
            .then_some(result)
    }

    pub(super) fn refill_due(&self) -> bool {
        let floor = self.first_end.load(Ordering::Acquire);
        let first = self.cuts.partition_point(|cut| cut.end < floor);
        let end = (first + LIVE_CUTS).min(self.cuts.len());
        let scheduled = self.scheduled_through.load(Ordering::Relaxed);
        end > scheduled
            && (end == self.cuts.len() || end - scheduled >= LIVE_CUTS / 2)
            && self
                .scheduled_through
                .compare_exchange(scheduled, end, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
    }

    pub(super) fn fill(&self) {
        use rayon::iter::{IntoParallelIterator, ParallelIterator};

        let floor = self.first_end.load(Ordering::Acquire);
        let first = self.cuts.partition_point(|cut| cut.end < floor);
        let end = (first + LIVE_CUTS).min(self.cuts.len());
        let next = AtomicUsize::new(first);
        let workers = rayon::current_num_threads()
            .saturating_sub(1)
            .clamp(1, LIVE_CUTS);
        (0..workers).into_par_iter().for_each(|_| {
            let cuts = std::iter::from_fn(|| {
                let at = next.fetch_add(1, Ordering::Relaxed);
                (at < end).then(|| &self.cuts[at])
            });
            let _ = crate::cli::recover_panic(|| self.fill_chunk(cuts));
        });
    }

    pub(super) fn dense(&self) -> bool {
        self.cuts.len() > 40 && self.cuts.last().is_some_and(|cut| cut.end >= 256 * 1024)
    }

    fn fill_chunk<'cut>(&self, cuts: impl Iterator<Item = &'cut Cut>) {
        let mut reader = syntax::DeclarationIndex::default();
        let mut exports = crate::source_model::ProjectExportIndex::default();
        let mut prior_options = None;
        for cut in cuts {
            if self.cancelled.load(Ordering::Relaxed) {
                break;
            }
            if !self.in_window(cut) {
                continue;
            }
            if cut.prefetch
                && let Some(ranges) = self.ranges(cut)
            {
                let source = self
                    .tape
                    .prefix(cut.end)
                    .expect("cut endpoints are recorded at tape character boundaries");
                if !cut.infer {
                    let _ = cut.exports.load(&self.first_end, cut.end, || {
                        Arc::new(exports.snapshot(source, &self.config, Some(&ranges)))
                    });
                    continue;
                }
                prior_options = cut
                    .inference
                    .load(&self.first_end, cut.end, || {
                        self.read_state(cut, &mut reader, &mut exports)
                    })
                    .flatten()
                    .map(|state| Arc::clone(&state.options));
            }
            if let Some(probe) = self.loaders.get(&cut.end)
                && let Some(options) = &prior_options
            {
                let _ = probe.result.load(&self.first_end, cut.end, || {
                    let result = super::literal_inputs(&probe.file.text[..probe.span.end], options)
                        .ok()
                        .and_then(|parsed| {
                            parsed
                                .inputs
                                .iter()
                                .any(|input| input.span == probe.span)
                                .then_some(LoaderPosition {
                                    document_start: parsed.document_start,
                                })
                        });
                    LoaderPrediction {
                        options: Arc::clone(options),
                        position: result,
                    }
                });
            }
        }
    }

    pub(super) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub(super) fn scanned(&self) -> (usize, usize) {
        (
            self.scanned_cuts.load(Ordering::Relaxed),
            self.scanned_bytes.load(Ordering::Relaxed),
        )
    }
}

/// For coincident cuts, retain the most complete work when deduplicating.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CutWork {
    Infer,
    Prefetch,
    OnDemand,
}

struct PlannedCut {
    end: usize,
    work: CutWork,
}

struct Prediction<'a> {
    root: &'a Path,
    selected: &'a HashSet<PathBuf>,
    config: &'a Config,
    compiled: &'a syntax::CompiledSyntax,
    context: &'a mut ProjectContext,
    active: HashSet<PathBuf>,
    tape: String,
    cuts: Vec<PlannedCut>,
    visits: usize,
    loaders: HashMap<usize, LoaderProbe>,
}

impl Prediction<'_> {
    fn cut(&mut self, work: CutWork) {
        if self.tape.len() >= 4096 {
            self.cuts.push(PlannedCut {
                end: self.tape.len(),
                work,
            });
        }
    }

    fn visit(&mut self, path: &Path, file: &Arc<ImportSource>) -> Option<()> {
        self.visits += 1;
        if self.visits > 128
            || self.cuts.len() > 512
            || self.active.len() >= 24
            || self.tape.len().checked_add(file.text.len())? > MAX_TAPE
        {
            return None;
        }
        self.active.insert(path.to_owned());
        let file_endinput = syntax::file_endinput(&file.text, self.config)
            .ok()
            .flatten();
        if self.selected.contains(path) {
            self.cut(CutWork::OnDemand);
        }
        let cursor = self.visit_loaders(path, file, file_endinput)?;
        self.tape.push_str(&super::project_file_segment(
            &file.text[cursor..],
            cursor,
            file_endinput,
        ));
        self.tape.push('\n');
        self.cut(if self.selected.contains(path) {
            CutWork::Infer
        } else {
            CutWork::OnDemand
        });
        self.active.remove(path);
        Some(())
    }

    fn visit_loaders(
        &mut self,
        path: &Path,
        file: &Arc<ImportSource>,
        file_endinput: Option<usize>,
    ) -> Option<usize> {
        let mut cursor = 0;
        if !file.candidates.is_empty() {
            let structural = file
                .candidates
                .iter()
                .any(|input| input.name.contains('\\'))
                || matches!(
                    path.extension().and_then(|extension| extension.to_str()),
                    Some("cls" | "sty")
                );
            let parsed = if structural {
                Some(
                    super::literal_inputs_with_syntax(&file.text, self.config, self.compiled)
                        .ok()?,
                )
            } else {
                None
            };
            for input in file.candidates.iter().take_while(|input| {
                file_endinput.is_none_or(|endinput| input.span.start < endinput)
            }) {
                let prefix = &file.text[..input.span.start];
                let line = prefix.rsplit('\n').next().unwrap_or(prefix);
                if line.contains('%')
                    || parsed.as_ref().is_some_and(|parsed| {
                        !parsed.inputs.iter().any(|active| active.span == input.span)
                    }) && !(input.name.contains('\\')
                        && super::literal_inputs_with_syntax(
                            &file.text[..input.span.end],
                            self.config,
                            self.compiled,
                        )
                        .is_ok_and(|prefix| {
                            prefix.inputs.iter().any(|active| active.span == input.span)
                        }))
                {
                    continue;
                }
                let name = syntax::command_at(&file.text, input.span.start)?.0;
                if matches!(name, "standaloneconfig" | "includestandalone") {
                    return None;
                }
                if super::ignored_resource_input(input, name, &self.config.syntax) {
                    continue;
                }
                let dynamic = input.name.contains('\\');
                let paths = if dynamic {
                    Vec::new()
                } else {
                    self.context
                        .loader_paths(&input.name, name, path, self.root, &self.config.syntax)
                        .ok()?
                };
                if paths.is_empty() && !dynamic {
                    continue;
                }
                if input.span.end >= 4096 && self.tape.len() >= super::LARGE_PROJECT_PREFIX {
                    self.loaders.insert(
                        self.tape.len(),
                        LoaderProbe {
                            file: Arc::clone(file),
                            span: input.span.clone(),
                            result: Checkpoint::new(),
                        },
                    );
                }
                self.tape.push_str(&super::project_file_segment(
                    &file.text[cursor..input.span.start],
                    cursor,
                    file_endinput,
                ));
                let preview = !file.text[cursor..input.span.start].trim().is_empty();
                self.cut(match (preview, dynamic) {
                    (false, _) => CutWork::OnDemand,
                    (true, false) => CutWork::Prefetch,
                    (true, true) => CutWork::Infer,
                });
                self.tape.push_str(&file.text[input.span.clone()]);
                self.tape.push('\n');
                let child_selected = paths
                    .last()
                    .is_some_and(|child| self.selected.contains(child));
                for child in paths {
                    self.visit_child(&child)?;
                }
                self.tape.push('\n');
                if self.selected.contains(path) {
                    self.cut(if child_selected {
                        CutWork::OnDemand
                    } else {
                        CutWork::Infer
                    });
                }
                cursor = input.span.end;
            }
        }
        Some(cursor)
    }

    fn visit_child(&mut self, child: &Path) -> Option<()> {
        if self.active.contains(child) {
            return Some(());
        }
        if !child.starts_with(self.root.parent()?)
            || !self.context.sources.contains(child).ok()?
                && std::fs::metadata(child).ok()?.len() > MAX_TAPE as u64
        {
            return None;
        }
        let child_file = self.context.sources.import(child, None).ok()?;
        self.visit(child, &child_file)
    }
}
