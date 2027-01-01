use super::{
    Config, ImportSource, Input, ProjectContext, SourceTape, Sources, StoredSource, syntax,
};
use crate::source::dependencies::{ReaderSettings, SourceRevision};
use crate::source_model::ProjectExportIndex;

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const MAX_TAPE: usize = 4 * 1024 * 1024;
const MAX_SCAN: usize = 24 * 1024 * 1024;
const LIVE_CUTS: usize = 8;
const CANCELLED: usize = usize::MAX;

struct Cut {
    end: usize,
    digest: blake3::Hash,
    position: usize,
    infer: bool,
    batch: Mutex<Option<Arc<Batch>>>,
}

type Batch = OnceLock<Option<Arc<PredictionState>>>;

impl Cut {
    const fn revision(&self) -> SourceRevision {
        SourceRevision {
            end: self.end,
            digest: self.digest,
        }
    }

    fn new(end: usize, digest: blake3::Hash, position: usize, infer: bool) -> Self {
        Self {
            end,
            digest,
            position,
            infer,
            batch: Mutex::default(),
        }
    }

    fn batch(&self, first: &AtomicUsize) -> Option<Arc<Batch>> {
        let mut slot = self.batch.lock().ok()?;
        if self.end < first.load(Ordering::Acquire) {
            return None;
        }
        Some(Arc::clone(slot.get_or_insert_default()))
    }

    fn retire(&self) {
        if let Ok(mut batch) = self.batch.lock() {
            batch.take();
        }
    }
}

pub(super) struct PredictionState {
    pub(super) options: Arc<Config>,
    pub(super) independent: bool,
    pub(super) boundary: syntax::DeclarationReuseBoundary,
    pub(super) reader: syntax::DeclarationIndex,
    pub(super) exports: Arc<super::DeclarationSnapshot>,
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

struct PredictionCursor {
    through: usize,
    reader: syntax::DeclarationIndex,
    exports: Box<ProjectExportIndex>,
}

#[derive(Default)]
struct ReplayWork {
    summary: Mutex<super::telemetry::ReplaySummary>,
    protection_us: AtomicUsize,
    inference_us: AtomicUsize,
    export_us: AtomicUsize,
    declarations: AtomicUsize,
    resumed: AtomicUsize,
    lexed: AtomicUsize,
    interpreted: AtomicUsize,
    traversed: AtomicUsize,
}

struct PredictionPlan {
    tape: syntax::ProtectionTape,
    config: Config,
    settings: ReaderSettings,
}

struct PredictionWindow {
    plan: Arc<PredictionPlan>,
    cursor: Option<PredictionCursor>,
}

pub(super) struct ProtectionRun {
    window: Mutex<Option<PredictionWindow>>,
    cuts: Vec<Cut>,
    first_end: AtomicUsize,
    scheduled_through: AtomicUsize,
    claimed_through: AtomicUsize,
    scanned_cuts: AtomicUsize,
    scanned_bytes: AtomicUsize,
    batched_controls: AtomicUsize,
    replay: ReplayWork,
}

impl ProtectionRun {
    pub(super) fn from_leaves(
        graph: &mut super::InputGraph,
        frame: &super::InputFrame,
        inputs: &[Input],
        context: &mut ProjectContext,
        config: &Config,
    ) -> Option<Arc<Self>> {
        let run = Self::plan_graph(graph, frame, inputs, context, config)?;
        let source = &mut graph.source;
        let end = source.len();
        source.full = super::SegmentStorage::Shared {
            text: run.plan()?.tape.storage(),
            end,
        };
        source.prediction = (Arc::downgrade(&run), end);
        if !source.has_compactions()
            && let Some(revision) = source.trusted_inference(&graph.declaration_index)
            && revision.end <= end
            && graph
                .declaration_index
                .protected_revision(revision, config)
                .is_some()
        {
            run.window.lock().ok()?.as_mut()?.cursor = Some(PredictionCursor {
                through: revision.end,
                reader: graph.declaration_index.clone(),
                exports: Box::new(
                    ProjectExportIndex::default()
                        .with_seed(graph.export_index.seed(), revision.end),
                ),
            });
        }
        Some(run)
    }

    fn plan(&self) -> Option<Arc<PredictionPlan>> {
        if self.first_end.load(Ordering::Acquire) == CANCELLED {
            return None;
        }
        Some(Arc::clone(&self.window.lock().ok()?.as_ref()?.plan))
    }

    fn plan_graph(
        graph: &super::InputGraph,
        frame: &super::InputFrame,
        inputs: &[Input],
        context: &mut ProjectContext,
        config: &Config,
    ) -> Option<Arc<Self>> {
        let path = &frame.path;
        let inputs = frame.file_endinput.map_or(inputs, |stop| {
            &inputs[..inputs.partition_point(|input| input.span.end <= stop.at)]
        });
        if !graph.lazy_children {
            return Self::from_cached_leaves(
                &graph.source,
                &frame.file,
                frame.cursor,
                inputs,
                path,
                &context.sources,
                config,
            );
        }
        let directory = path.parent()?;
        let target = Self::chapter_limit(graph, directory, &frame.file.text, inputs)?;
        Self::plan_leaves(
            &graph.source,
            &frame.file,
            frame.cursor,
            &inputs[..=target],
            Some(target),
            config,
            |index, name, _| {
                let resolved = context.input_path(name, path, path, true).ok()??;
                if !resolved.starts_with(directory)
                    || graph.selected.contains(&resolved) != (target == index)
                    || std::fs::metadata(&resolved).ok()?.len() > MAX_TAPE as u64
                {
                    return None;
                }
                context.sources.read(&resolved).ok()
            },
        )
    }

    pub(super) fn from_cached_leaves(
        prefix: &SourceTape,
        parent: &ImportSource,
        cursor: usize,
        inputs: &[Input],
        path: &Path,
        sources: &Sources,
        config: &Config,
    ) -> Option<Arc<Self>> {
        let directory = path.parent()?;
        Self::plan_leaves(
            prefix,
            parent,
            cursor,
            inputs,
            None,
            config,
            |_, name, command| {
                let mut child = directory.join(name);
                if matches!(command, "input" | "include")
                    && child.extension().is_none_or(|ext| ext != "tex")
                {
                    child = child.with_added_extension("tex");
                }
                let file = sources.files.lock().ok()?.get(&child).cloned()?;
                let Ok(StoredSource::Decoded(leaf)) = file.get()? else {
                    return None;
                };
                Some(Arc::clone(leaf))
            },
        )
    }

    fn prefetch_leaf(text: &str, index: usize, target: Option<usize>) -> bool {
        target.is_none()
            || target == Some(index)
            || index == 0
            || syntax::has_analysis_declaration_tokens(text)
            || memchr::memchr_iter(b'[', text.as_bytes()).count()
                != memchr::memchr_iter(b']', text.as_bytes()).count()
    }

    fn plan_leaves(
        prefix: &SourceTape,
        parent: &ImportSource,
        mut cursor: usize,
        inputs: &[Input],
        target: Option<usize>,
        config: &Config,
        mut read: impl FnMut(usize, &str, &str) -> Option<Arc<super::SourceFile>>,
    ) -> Option<Arc<Self>> {
        if prefix.len() > MAX_TAPE || inputs.len() + usize::from(target.is_some()) < 3 {
            return None;
        }
        let mut planned = Vec::new();
        let mut length = prefix.len();
        let mut cuts = Vec::new();
        let mut scan = 0;
        for (index, input) in inputs.iter().take(16).enumerate() {
            let (command, _) = syntax::command_at(&parent.text, input.span.start)?;
            let name = input.name(&parent.text, command);
            if !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_./".contains(&byte))
            {
                break;
            }
            let Some(leaf) = read(index, &name, command) else {
                break;
            };
            let segment = parent.text.get(cursor..input.span.end)?;
            let leaf_endinput = Self::leaf_stop(&leaf.text, config).ok()?;
            let end = length
                .checked_add(segment.len())?
                .checked_add(leaf.text.len())?
                .checked_add(if target == Some(index) { 2 } else { 3 })?;
            if end > MAX_TAPE
                || scan + end > MAX_SCAN
                || super::input_candidates(&leaf.text)
                    .any(|input| leaf_endinput.is_none_or(|stop| input.span.start < stop.limit))
            {
                break;
            }
            if target == Some(index) {
                let before_child = length + segment.len() + 1;
                scan += before_child;
                if scan + end > MAX_SCAN {
                    return None;
                }
                cuts.push((before_child, false));
            }
            length = end;
            if Self::prefetch_leaf(&leaf.text, index, target) {
                cuts.push((end, target.is_some()));
                scan += end;
            }
            planned.push((segment, leaf, leaf_endinput));
            cursor = input.span.end;
        }
        (cuts.len() >= 3).then(|| {
            let last = cuts.last().expect("verified cuts").0;
            let mut tape = String::with_capacity(last);
            prefix
                .full
                .visit(0..prefix.len(), |part| tape.push_str(part));
            for (index, (segment, leaf, stop)) in planned.into_iter().enumerate() {
                tape.push_str(segment);
                tape.push('\n');
                tape.push_str(&super::project_file_segment(&leaf.text, 0, stop));
                tape.push('\n');
                if target != Some(index) {
                    tape.push('\n');
                }
                if tape.len() == last {
                    break;
                }
            }
            debug_assert_eq!(tape.len(), last);
            let (mut hasher, mut start) = prefix.ledger.as_ref().map_or_else(
                || (blake3::Hasher::new(), 0),
                |ledger| (ledger.raw.clone(), prefix.len()),
            );
            let cuts = cuts
                .into_iter()
                .enumerate()
                .map(|(position, (end, infer))| {
                    hasher.update(&tape.as_bytes()[start..end]);
                    start = end;
                    Cut::new(end, hasher.finalize(), position, infer)
                })
                .collect();
            Arc::new(Self {
                window: Mutex::new(Some(PredictionWindow {
                    plan: Arc::new(PredictionPlan {
                        tape: syntax::ProtectionTape::new(tape),
                        config: config.clone(),
                        settings: config.into(),
                    }),
                    cursor: None,
                })),
                cuts,
                first_end: AtomicUsize::new(0),
                scheduled_through: AtomicUsize::new(LIVE_CUTS),
                claimed_through: AtomicUsize::new(0),
                scanned_cuts: AtomicUsize::new(0),
                scanned_bytes: AtomicUsize::new(0),
                batched_controls: AtomicUsize::new(0),
                replay: ReplayWork::default(),
            })
        })
    }

    fn chapter_limit(
        graph: &super::InputGraph,
        directory: &Path,
        source: &str,
        inputs: &[Input],
    ) -> Option<usize> {
        let goal = graph.selected.iter().next()?;
        let index = inputs.iter().take(16).position(|input| {
            let Some((command, _)) = syntax::command_at(source, input.span.start) else {
                return false;
            };
            let name = input.name(source, command);
            let child = directory.join(&*name);
            child == *goal || child.with_added_extension("tex") == *goal
        })?;
        (index >= 1 && !graph.source.has_compactions()).then_some(index)
    }

    pub(super) fn advance(self: &Arc<Self>, source: &mut SourceTape) {
        let Some(plan) = self.plan() else {
            return;
        };
        let end = source.len();
        if !self.matches_prefix(source, &plan.tape) {
            self.cancel();
            return;
        }
        if !std::ptr::eq(source.prediction.0.as_ptr(), self.as_ref()) {
            source.prediction.0 = Arc::downgrade(self);
        }
        source.prediction.1 = end;
        let old = self.first_end.fetch_max(end, Ordering::AcqRel);
        if old >= end {
            return;
        }
        let start = self.cuts.partition_point(|cut| cut.end < old);
        let finish = self.cuts.partition_point(|cut| cut.end < end);
        for cut in &self.cuts[start..finish] {
            cut.retire();
        }
    }

    fn window_end(&self, first: usize) -> usize {
        (first + LIVE_CUTS).min(self.cuts.len())
    }

    fn in_window(&self, cut: &Cut) -> bool {
        let floor = self.first_end.load(Ordering::Acquire);
        cut.end >= floor
            && (cut.position < LIVE_CUTS || self.cuts[cut.position - LIVE_CUTS].end < floor)
    }

    fn record_time(counter: &AtomicUsize, elapsed: Duration) {
        let micros = usize::try_from(elapsed.as_micros()).unwrap_or(usize::MAX);
        counter.fetch_add(micros, Ordering::Relaxed);
    }

    fn leaf_stop(
        source: &str,
        config: &Config,
    ) -> Result<Option<super::FileStop>, crate::FormatError> {
        if !super::has_file_stop(source) && !config.syntax.may_translate_fragment(source) {
            return Ok(None);
        }
        let mut index = crate::source_model::ProjectReadIndex::default();
        let batch = index.read_literal(source, config, None, None, SourceRevision::new(source))?;
        Ok(batch
            .output
            .endinput
            .map(|at| super::FileStop::command(source, at, config)))
    }

    fn matches_prefix(&self, source: &SourceTape, tape: &syntax::ProtectionTape) -> bool {
        let start = if std::ptr::eq(source.prediction.0.as_ptr(), self) {
            if source.prediction.1 == source.len()
                || matches!(&source.full, super::SegmentStorage::Shared { text, .. } if tape.owns(text))
            {
                return true;
            }
            source.prediction.1
        } else {
            0
        };
        tape.prefix(source.len())
            .is_some_and(|text| source.matches_since(start, text))
    }

    fn cut_at(&self, source: &SourceTape, tape: &syntax::ProtectionTape) -> Option<&Cut> {
        let index = self
            .cuts
            .binary_search_by_key(&source.len(), |cut| cut.end)
            .ok()?;
        if !self.matches_prefix(source, tape) {
            self.cancel();
            return None;
        }
        self.in_window(&self.cuts[index])
            .then_some(&self.cuts[index])
    }

    pub(super) fn infer_at(
        &self,
        source: &SourceTape,
        config: &Config,
        reader: &syntax::DeclarationIndex,
        exports: &mut ProjectExportIndex,
    ) -> Option<Arc<PredictionState>> {
        let plan = self.plan()?;
        if !plan.settings.matches(config) {
            return None;
        }
        let cut = self.cut_at(source, &plan.tape)?;
        let batch = cut.batch(&self.first_end)?;
        let state = batch
            .get_or_init(|| {
                let prior = (!source.has_compactions()
                    && source.trusted_inference(reader).is_some())
                .then_some(reader);
                self.predict(cut, &plan, prior, Some(&*exports))
            })
            .as_ref()?;
        let mut guard = self.window.lock().ok()?;
        let window = guard.as_mut()?;
        if !self.in_window(cut) {
            return None;
        }
        if cut.position + 1 == self.cuts.len()
            && let Some(cursor) = window.cursor.take_if(|cursor| {
                cursor.through == cut.end && cursor.exports.input.revision() == Some(cut.revision())
            })
        {
            *exports = *cursor.exports;
        }
        drop(guard);
        Some(Arc::clone(state))
    }

    pub(super) fn preview_storage(&self, source: &SourceTape, suffix: &str) -> Option<Arc<String>> {
        let plan = self.plan()?;
        let end = source.len().checked_add(suffix.len())?;
        let text = plan.tape.prefix(end)?;
        if text.get(source.len()..)? != suffix || !self.matches_prefix(source, &plan.tape) {
            return None;
        }
        Some(plan.tape.storage())
    }

    fn suffix_cut(&self, source: &SourceTape, suffix: &str, separator: &str) -> Option<&Cut> {
        let length = source
            .len()
            .checked_add(suffix.len())?
            .checked_add(separator.len())?;
        let index = self
            .cuts
            .binary_search_by_key(&length, |cut| cut.end)
            .ok()?;
        let cut = &self.cuts[index];
        let plan = self.plan()?;
        if !self.in_window(cut) || !self.matches_prefix(source, &plan.tape) {
            return None;
        }
        let text = plan.tape.prefix(length)?.strip_suffix(separator)?;
        (text.get(source.len()..) == Some(suffix)).then_some(cut)
    }

    pub(super) fn plans_line(&self, source: &SourceTape, suffix: &str) -> bool {
        ["\n", "\n\n"].iter().any(|separator| {
            self.suffix_cut(source, suffix, separator)
                .is_some_and(|cut| cut.infer)
        })
    }

    fn predict(
        &self,
        cut: &Cut,
        plan: &PredictionPlan,
        prior: Option<&syntax::DeclarationIndex>,
        foreground: Option<&ProjectExportIndex>,
    ) -> Option<Arc<PredictionState>> {
        let selected = {
            let mut guard = self.window.lock().ok()?;
            let slot = &mut guard.as_mut()?.cursor;
            if !self.in_window(cut) {
                return None;
            }
            let selected = slot
                .take_if(|cursor| cursor.through < cut.end)
                .ok_or_else(|| {
                    slot.as_ref()
                        .map(|cursor| cursor.exports.seed())
                        .or_else(|| foreground.map(ProjectExportIndex::seed))
                });
            drop(guard);
            selected
        };
        let (mut reader, mut exports) = match selected {
            Ok(cursor) => (cursor.reader, cursor.exports),
            Err(seed) => {
                let mut branch = Box::new(
                    plan.tape
                        .export_index()
                        .with_seed(seed.unwrap_or_default(), cut.end),
                );
                if cut.position > 0 && self.scanned_cuts.load(Ordering::Relaxed) != 0 {
                    plan.tape.share_tokens(&mut branch);
                }
                (prior.cloned().unwrap_or_default(), branch)
            }
        };
        if !self.in_window(cut) {
            return None;
        }
        reader.offer_prefix(reader.published_revision());
        let result = self.execute(cut, plan, &mut reader, &mut exports);
        let mut guard = self.window.lock().ok()?;
        let window = guard.as_mut()?;
        if !self.in_window(cut) {
            return None;
        }
        if (result.is_some() || cut.position + 1 < self.cuts.len())
            && exports.input.revision() == Some(cut.revision())
            && window
                .cursor
                .as_ref()
                .is_none_or(|cursor| cursor.through < cut.end)
        {
            window.cursor = Some(PredictionCursor {
                through: cut.end,
                reader,
                exports,
            });
        }
        drop(guard);
        result
    }

    fn execute(
        &self,
        cut: &Cut,
        plan: &PredictionPlan,
        reader: &mut syntax::DeclarationIndex,
        exports: &mut ProjectExportIndex,
    ) -> Option<Arc<PredictionState>> {
        let source = plan.tape.prefix(cut.end)?;
        let before = exports.protection_work();
        self.scanned_cuts.fetch_add(1, Ordering::Relaxed);
        let started = Instant::now();
        let mut snapshot = None;
        let result = reader.infer_with_export_index(source, &plan.config, exports, &mut snapshot);
        let elapsed = started.elapsed();
        let work = exports.protection_work();
        let protection = work.protection_time.saturating_sub(before.protection_time);
        Self::record_time(&self.replay.protection_us, protection);
        self.scanned_bytes.fetch_add(
            work.visited.saturating_sub(before.visited),
            Ordering::Relaxed,
        );
        self.batched_controls.fetch_add(
            work.batched_controls
                .saturating_sub(before.batched_controls),
            Ordering::Relaxed,
        );
        let inference = elapsed
            .saturating_sub(protection)
            .saturating_sub(exports.last_export_elapsed);
        Self::record_time(&self.replay.inference_us, inference);
        if let Ok(mut summary) = self.replay.summary.lock() {
            summary.prediction_inputs(before.inputs, work.inputs);
            summary.declaration(reader);
        }
        let (scanned, incremental) = reader.scan_work();
        self.replay
            .declarations
            .fetch_add(scanned, Ordering::Relaxed);
        if incremental {
            self.replay
                .resumed
                .fetch_add(cut.end - scanned, Ordering::Relaxed);
        }
        self.record_exports(cut.end, exports);
        let (options, independent, boundary) = result.ok()?;
        reader.protected_revision(cut.revision(), &plan.config)?;
        Some(Arc::new(PredictionState {
            options: Arc::new(options),
            independent,
            boundary,
            reader: reader.clone(),
            exports: Arc::new(snapshot?),
        }))
    }

    fn record_exports(&self, end: usize, exports: &ProjectExportIndex) {
        if let Ok(mut summary) = self.replay.summary.lock() {
            summary.observe(exports);
        }
        Self::record_time(&self.replay.export_us, exports.last_export_elapsed);
        self.replay
            .traversed
            .fetch_add(exports.last_semantic_span(), Ordering::Relaxed);
        self.replay
            .lexed
            .fetch_add(exports.last_lexed_bytes(), Ordering::Relaxed);
        self.replay.interpreted.fetch_add(
            end.saturating_sub(exports.last_semantic_start()),
            Ordering::Relaxed,
        );
    }

    pub(super) fn refill_due(&self) -> bool {
        let floor = self.first_end.load(Ordering::Acquire);
        if floor == CANCELLED {
            return false;
        }
        let first = self.cuts.partition_point(|cut| cut.end < floor);
        let end = self.window_end(first);
        let scheduled = self.scheduled_through.load(Ordering::Relaxed);
        end > scheduled
            && (end == self.cuts.len() || end - scheduled >= LIVE_CUTS / 2)
            && self
                .scheduled_through
                .compare_exchange(scheduled, end, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
    }

    pub(super) fn fill(&self) {
        let floor = self.first_end.load(Ordering::Acquire);
        if floor == CANCELLED {
            return;
        }
        let first = self.cuts.partition_point(|cut| cut.end < floor);
        let end = self.window_end(first);
        let first = first.max(self.claimed_through.fetch_max(end, Ordering::Relaxed));
        if first >= end {
            return;
        }
        let _ = crate::cli::recover_panic(|| self.fill_chunk(&self.cuts[first..end]));
    }

    fn fill_chunk(&self, cuts: &[Cut]) {
        let Some(plan) = self.plan() else {
            return;
        };
        for cut in cuts {
            if self.first_end.load(Ordering::Acquire) == CANCELLED {
                break;
            }
            if !self.in_window(cut) {
                continue;
            }
            if let Some(batch) = cut.batch(&self.first_end) {
                batch.get_or_init(|| self.predict(cut, &plan, None, None));
            }
        }
    }

    pub(super) fn cancel(&self) {
        let window = {
            let mut guard = self
                .window
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.first_end.store(CANCELLED, Ordering::Release);
            guard.take()
        };
        if window.is_some() {
            for cut in &self.cuts {
                cut.retire();
            }
        }
    }

    pub(super) fn record_work(&self, metrics: &mut super::ProjectMetrics) {
        if let Ok(summary) = self.replay.summary.lock() {
            metrics.replay += &*summary;
        }
        metrics.ahead_cuts = self.scanned_cuts.load(Ordering::Relaxed);
        metrics.ahead_batched_controls = self.batched_controls.load(Ordering::Relaxed);
        metrics.ahead_bytes = self.scanned_bytes.load(Ordering::Relaxed);
        metrics.ahead_declarations = self.replay.declarations.load(Ordering::Relaxed);
        metrics.ahead_resumed = self.replay.resumed.load(Ordering::Relaxed);
        metrics.ahead_lexed = self.replay.lexed.load(Ordering::Relaxed);
        metrics.ahead_interpreted = self.replay.interpreted.load(Ordering::Relaxed);
        metrics.ahead_traversed = self.replay.traversed.load(Ordering::Relaxed);
        metrics.ahead_protection_us = self.replay.protection_us.load(Ordering::Relaxed);
        metrics.ahead_inference_us = self.replay.inference_us.load(Ordering::Relaxed);
        metrics.ahead_export_us = self.replay.export_us.load(Ordering::Relaxed);
    }
}
