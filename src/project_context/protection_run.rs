use super::{
    Config, ImportSource, Input, LoaderPosition, ProjectContext, Sources, StoredSource, syntax,
};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

const MAX_TAPE: usize = 4 * 1024 * 1024;
const MAX_SCAN: usize = 24 * 1024 * 1024;

struct Cut {
    end: usize,
    prefetch: bool,
    infer: bool,
    ranges: OnceLock<Option<Arc<Vec<Range<usize>>>>>,
    inference: OnceLock<Option<PredictionState>>,
    exports: OnceLock<super::DeclarationSnapshot>,
}

struct LoaderProbe {
    file: Arc<ImportSource>,
    span: Range<usize>,
    result: OnceLock<LoaderPrediction>,
}

pub(super) struct LoaderPrediction {
    options: Arc<Config>,
    pub(super) position: Option<LoaderPosition>,
}

pub(super) struct PredictionState {
    pub(super) options: Config,
    pub(super) independent: bool,
    pub(super) boundary: syntax::DeclarationReuseBoundary,
    pub(super) reader: syntax::DeclarationIndex,
    pub(super) exports: Option<super::DeclarationSnapshot>,
}

pub(super) struct ProtectionRun {
    tape: syntax::ProtectionTape,
    cuts: Vec<Cut>,
    config: Config,
    compiled: Option<syntax::CompiledSyntax>,
    cancelled: AtomicBool,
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
                            ranges: OnceLock::new(),
                            inference: OnceLock::new(),
                            exports: OnceLock::new(),
                        }
                    })
                    .collect(),
                config: config.clone(),
                compiled: Some(compiled),
                cancelled: AtomicBool::new(false),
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
                ranges: OnceLock::new(),
                inference: OnceLock::new(),
                exports: OnceLock::new(),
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
                loaders: HashMap::new(),
            })
        })
    }

    fn ranges<'cut>(&self, cut: &'cut Cut) -> Option<&'cut Arc<Vec<Range<usize>>>> {
        cut.ranges
            .get_or_init(|| {
                std::panic::catch_unwind(|| {
                    self.tape
                        .ranges(cut.end, &self.config, self.compiled.as_ref())
                })
                .ok()??
                .ok()
                .map(Arc::new)
            })
            .as_ref()
    }

    pub(super) fn at(&self, source: &str) -> Option<&[Range<usize>]> {
        self.shared_at(source).map(|ranges| ranges.as_slice())
    }

    pub(super) fn shared_at(&self, source: &str) -> Option<&Arc<Vec<Range<usize>>>> {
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
        Some(&self.cuts[index])
    }

    pub(super) fn inference(&self, source: &str) -> Option<&PredictionState> {
        let cut = self.cut_at(source)?;
        if !cut.infer || !cut.prefetch {
            return None;
        }
        if self.dense() {
            return cut.inference.get()?.as_ref();
        }
        cut.inference
            .get_or_init(|| {
                self.read_state(
                    cut,
                    &mut syntax::DeclarationIndex::default(),
                    &mut tift::source_model::ProjectExportIndex::default(),
                )
            })
            .as_ref()
    }

    pub(super) fn infer_at(
        &self,
        source: &str,
        reader: &syntax::DeclarationIndex,
        exports: &mut tift::source_model::ProjectExportIndex,
    ) -> Option<&PredictionState> {
        let cut = self.cut_at(source)?;
        if !cut.infer || !cut.prefetch {
            return None;
        }
        cut.inference
            .get_or_init(|| self.read_state(cut, &mut reader.clone(), exports))
            .as_ref()
    }

    pub(super) fn suffix_state(
        &self,
        source: &str,
        suffix: &str,
        newline: bool,
    ) -> Option<&PredictionState> {
        let length = source
            .len()
            .checked_add(suffix.len())?
            .checked_add(usize::from(newline))?;
        let index = self
            .cuts
            .binary_search_by_key(&length, |cut| cut.end)
            .ok()?;
        let state = self.cuts[index].inference.get()?.as_ref()?;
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
        exports: &mut tift::source_model::ProjectExportIndex,
    ) -> Option<PredictionState> {
        let ranges = self.ranges(cut)?;
        let source = self.tape.prefix(cut.end)?;
        reader.supply_protection(source, &self.config, Arc::clone(ranges));
        let mut snapshot = None;
        let (options, independent, boundary) = reader
            .infer_with_export_index(source, &self.config, exports, &mut snapshot)
            .ok()?;
        Some(PredictionState {
            options,
            independent,
            boundary,
            reader: reader.clone(),
            exports: snapshot,
        })
    }

    pub(super) fn exports(
        &self,
        source: &str,
        reader: &syntax::DeclarationIndex,
        exports: &mut tift::source_model::ProjectExportIndex,
    ) -> Option<&super::DeclarationSnapshot> {
        let cut = self.cut_at(source)?;
        if cut.infer && cut.prefetch {
            return self.infer_at(source, reader, exports)?.exports.as_ref();
        }
        let ranges = self.ranges(cut)?;
        Some(
            cut.exports
                .get_or_init(|| exports.snapshot(source, &self.config, Some(ranges))),
        )
    }

    pub(super) fn loader(
        &self,
        end: usize,
        file: &Arc<ImportSource>,
        input: &Input,
        options: &Config,
    ) -> Option<&LoaderPrediction> {
        let probe = self.loaders.get(&end)?;
        let result = probe.result.get()?;
        (Arc::ptr_eq(file, &probe.file)
            && probe.span == input.span
            && result.options.syntax == options.syntax
            && result.options.protect == options.protect)
            .then_some(result)
    }

    pub(super) fn fill(&self) {
        use rayon::iter::{IntoParallelIterator, ParallelIterator};

        if self.dense() {
            let workers = rayon::current_num_threads().saturating_sub(1).max(1);
            let mut cost = 0usize;
            let cumulative: Vec<_> = self
                .cuts
                .iter()
                .map(|cut| {
                    cost += if cut.prefetch { cut.end } else { 0 };
                    cost
                })
                .collect();
            let first = cost / (2 * (workers + 1));
            let boundary = |part| {
                cumulative.partition_point(|&sum| sum <= first + (cost - first) * part / workers)
            };
            (0..workers).into_par_iter().for_each(|worker| {
                let start = boundary(worker);
                let end = boundary(worker + 1);
                let _ = crate::cli::recover_panic(|| self.fill_chunk(self.cuts[start..end].iter()));
            });
            return;
        }
        let next = AtomicUsize::new(0);
        let workers = rayon::current_num_threads().saturating_sub(1).max(1);
        (0..workers).into_par_iter().for_each(|_| {
            let cuts = std::iter::from_fn(|| self.cuts.get(next.fetch_add(1, Ordering::Relaxed)));
            let _ = crate::cli::recover_panic(|| self.fill_chunk(cuts));
        });
    }

    pub(super) fn dense(&self) -> bool {
        self.cuts.len() > 40 && self.cuts.last().is_some_and(|cut| cut.end >= 256 * 1024)
    }

    fn fill_chunk<'cut>(&self, cuts: impl Iterator<Item = &'cut Cut>) {
        let mut reader = syntax::DeclarationIndex::default();
        let mut exports = tift::source_model::ProjectExportIndex::default();
        let mut prior_options = None;
        for cut in cuts {
            if self.cancelled.load(Ordering::Relaxed) {
                break;
            }
            if cut.prefetch
                && let Some(ranges) = self.ranges(cut)
            {
                let source = self
                    .tape
                    .prefix(cut.end)
                    .expect("cut endpoints are recorded at tape character boundaries");
                if !cut.infer {
                    let _ = cut
                        .exports
                        .get_or_init(|| exports.snapshot(source, &self.config, Some(ranges)));
                    continue;
                }
                let _ = cut
                    .inference
                    .get_or_init(|| self.read_state(cut, &mut reader, &mut exports));
                prior_options = cut
                    .inference
                    .get()
                    .and_then(|state| state.as_ref())
                    .map(|state| Arc::new(state.options.clone()));
            }
            if let Some(probe) = self.loaders.get(&cut.end)
                && let Some(options) = &prior_options
            {
                let _ = probe.result.get_or_init(|| {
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
        self.cuts
            .iter()
            .filter(|cut| cut.ranges.get().is_some())
            .fold((0, 0), |(cuts, bytes), cut| (cuts + 1, bytes + cut.end))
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
                            result: OnceLock::new(),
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
