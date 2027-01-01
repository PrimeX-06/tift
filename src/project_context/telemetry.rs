use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::layout::document_trace::DocumentEndWork;
use crate::syntax::ReaderInputs;

use super::InputGraph;

#[derive(Default)]
pub(super) struct ReplaySummary {
    bindings: Duration,
    materialize: Duration,
    declarations: BTreeMap<&'static str, usize>,
    decisions: BTreeMap<crate::source_model::ExportDecision, usize>,
    revision_bytes: usize,
    declaration_hashed: usize,
    boundary_input: usize,
    ahead_inputs: ReaderInputs,
    raw_tokens: usize,
    reused_blocks: usize,
    reused_bytes: usize,
}

impl ReaderInputs {
    const fn accumulate(&mut self, before: Self, after: Self) {
        self.raw_probe += after.raw_probe.saturating_sub(before.raw_probe);
        self.environment += after.environment.saturating_sub(before.environment);
        self.definition_projection += after
            .definition_projection
            .saturating_sub(before.definition_projection);
        self.definition_scanned += after
            .definition_scanned
            .saturating_sub(before.definition_scanned);
        self.definition_reused += after
            .definition_reused
            .saturating_sub(before.definition_reused);
        self.definition_prefix += after
            .definition_prefix
            .saturating_sub(before.definition_prefix);
        self.definition_resume += after
            .definition_resume
            .saturating_sub(before.definition_resume);
        self.definition_steps += after
            .definition_steps
            .saturating_sub(before.definition_steps);
        self.definition_rule_updates += after
            .definition_rule_updates
            .saturating_sub(before.definition_rule_updates);
        self.definition_scope_events += after
            .definition_scope_events
            .saturating_sub(before.definition_scope_events);
        self.definition_retained += after
            .definition_retained
            .saturating_sub(before.definition_retained);
        self.definition_added += after
            .definition_added
            .saturating_sub(before.definition_added);
        self.conditional += after.conditional.saturating_sub(before.conditional);
        self.conditional_visited += after
            .conditional_visited
            .saturating_sub(before.conditional_visited);
    }

    fn report(self, root: &Path, channel: &str) {
        eprintln!(
            "trace: project-reader-inputs: root={}, channel={}, raw-probe-bytes={}, environment-input-bytes={}, conditional-token-limit-bytes={}, conditional-visited-bytes={}, definition-projection-bytes={}, definition-scanned-bytes={}, definition-reused-bytes={}, definition-prefix-bytes={}, definition-resume-bytes={}, definition-reader-steps={}, definition-rule-updates={}, definition-scope-events={}, definition-retained-nodes={}, definition-added-nodes={}",
            root.display(),
            channel,
            self.raw_probe,
            self.environment,
            self.conditional,
            self.conditional_visited,
            self.definition_projection,
            self.definition_scanned,
            self.definition_reused,
            self.definition_prefix,
            self.definition_resume,
            self.definition_steps,
            self.definition_rule_updates,
            self.definition_scope_events,
            self.definition_retained,
            self.definition_added,
        );
    }
}

impl ReplaySummary {
    pub(super) const fn prediction_inputs(&mut self, before: ReaderInputs, after: ReaderInputs) {
        self.ahead_inputs.accumulate(before, after);
    }

    pub(super) fn report_reader(index: &crate::source_model::ProjectExportIndex) {
        let work = index.protection_work();
        eprintln!(
            "trace: project-reader-position: passes={}, visited={}, resumed={}, frontier={}, pending={:?}",
            work.passes, work.visited, work.resumed, work.frontier, work.pending
        );
    }

    pub(super) fn declaration(&mut self, reader: &crate::syntax::DeclarationIndex) {
        let (hashed, boundary) = reader.revision_work();
        let (bindings, materialize) = reader.reader_times();
        self.bindings += bindings;
        self.materialize += materialize;
        self.declaration_hashed += hashed;
        self.boundary_input += boundary;
        *self.declarations.entry(reader.replay_reason()).or_default() += 1;
    }

    pub(super) fn observe(
        &mut self,
        index: &crate::source_model::ProjectExportIndex,
    ) -> crate::source_model::ExportDecision {
        let (decision, tokens, bytes) = index.replay_work();
        *self.decisions.entry(decision).or_default() += 1;
        self.revision_bytes += bytes;
        self.raw_tokens += tokens;
        self.reused_blocks += index.progress.reused_blocks;
        self.reused_bytes += index.progress.reused_bytes;
        decision
    }
}

impl std::ops::AddAssign<&Self> for ReplaySummary {
    fn add_assign(&mut self, other: &Self) {
        for (&reason, &count) in &other.declarations {
            *self.declarations.entry(reason).or_default() += count;
        }
        for (&reason, &count) in &other.decisions {
            *self.decisions.entry(reason).or_default() += count;
        }
        self.revision_bytes += other.revision_bytes;
        self.bindings += other.bindings;
        self.materialize += other.materialize;
        self.declaration_hashed += other.declaration_hashed;
        self.boundary_input += other.boundary_input;
        self.ahead_inputs
            .accumulate(ReaderInputs::default(), other.ahead_inputs);
        self.raw_tokens += other.raw_tokens;
        self.reused_blocks += other.reused_blocks;
        self.reused_bytes += other.reused_bytes;
    }
}

macro_rules! project_metrics {
    ($($name:ident: $ty:ty),+ $(,)?) => {
        #[derive(Default)]
        pub(super) struct ProjectMetrics {
            pub(super) replay: ReplaySummary,
            $(pub(super) $name: $ty),+
        }

        impl ProjectMetrics {
            fn accumulate(&mut self, graph: Self) {
                self.replay += &graph.replay;
                $(self.$name += graph.$name;)+
            }
        }
    };
}

project_metrics! {
    graphs: usize,
    files: usize,
    visits: usize,
    elapsed: Duration,
    enter_elapsed: Duration,
    resolve_elapsed: Duration,
    return_elapsed: Duration,
    finish_elapsed: Duration,
    source_bytes: usize,
    graph_hashed_bytes: usize,
    append_calls: usize,
    appended_bytes: usize,
    declaration_calls: usize,
    declaration_input_bytes: usize,
    declaration_scan_bytes: usize,
    protection_scan_bytes: usize,
    declaration_incremental_calls: usize,
    declaration_full_scans: usize,
    declaration_elapsed: Duration,
    declaration_cache_hits: usize,
    projected_lexed_bytes: usize,
    projection_retries: usize,
    projection_retry_scanned: usize,
    preview_retries: usize,
    preview_retry_scanned: usize,
    export_calls: usize,
    export_input_bytes: usize,
    export_lexed_bytes: usize,
    export_resumed_prefix_bytes: usize,
    export_semantic_replay_input_bytes: usize,
    export_traversed_bytes: usize,
    export_checkpoint_hits: usize,
    export_full_replay_calls: usize,
    export_protection_input_bytes: usize,
    reader_batches: usize,
    segment_probes: usize,
    segment_resumes: usize,
    segment_frozen_bytes: usize,
    reader_preview_visited: usize,
    reader_preview_lexed: usize,
    dynamic_reads: usize,
    local_reads: usize,
    local_hashed: usize,
    local_visited: usize,
    local_lexed: usize,
    local_layout: usize,
    local_resumed: usize,
    local_fallback: usize,
    local_rewinds: usize,
    inherited_requests: usize,
    raw_boundary_requests: usize,
    raw_boundary_visited: usize,
    raw_boundary_input: usize,
    inherited_visited: usize,
    dynamic_visited: usize,
    dynamic_lexed: usize,
    dynamic_rebuilds: usize,
    dynamic_rebuilt_bytes: usize,
    dynamic_resume_bytes: usize,
    prediction_copy_bytes: usize,
    prediction_shared_bytes: usize,
    peak_tape_capacity: usize,
    reader_visited: usize,
    reader_offers: usize,
    reader_compacted_input: usize,
    reader_failures: usize,
    ahead_cuts: usize,
    ahead_batched_controls: usize,
    ahead_bytes: usize,
    ahead_declarations: usize,
    ahead_resumed: usize,
    ahead_lexed: usize,
    ahead_interpreted: usize,
    ahead_traversed: usize,
    ahead_protection_us: usize,
    ahead_inference_us: usize,
    ahead_export_us: usize,
    export_ahead_hits: usize,
    loader_ahead_hits: usize,
    export_elapsed: Duration,
    export_cache_hits: usize,
    prefix_calls: usize,
    prefix_preview_calls: usize,
    prefix_input_bytes: usize,
    prefix_elapsed: Duration,
    document_end_calls: usize,
    document_comment_reads: usize,
    document_comment_visited: usize,
    document_comment_lexed: usize,
    document_end_indexed_candidates: usize,
    document_end_locally_skipped: usize,
    document_end_project_fallbacks: usize,
    document_end_elapsed: Duration,
    document_end_candidate_index_lookups: usize,
    document_end_candidate_index_build_bytes: usize,
    document_end_candidate_elapsed: Duration,
    document_end_candidate_rescan_calls: usize,
    document_end_candidate_rescan_bytes: usize,
    document_end_candidate_rescan_candidates: usize,
    document_end_candidate_rescan_elapsed: Duration,
    document_end_protection_calls: usize,
    document_end_protection_full_replay_calls: usize,
    document_end_protection_full_replay_bytes: usize,
    document_end_protection_full_replay_elapsed: Duration,
    document_end_model_calls: usize,
    document_end_model_full_replay_calls: usize,
    document_end_model_full_replay_bytes: usize,
    document_end_model_full_replay_elapsed: Duration,
}

impl ProjectMetrics {
    pub(super) fn record_document_end(&mut self, work: &DocumentEndWork) {
        self.document_end_calls += work.calls;
        self.document_end_indexed_candidates += work.indexed_candidates;
        self.document_end_locally_skipped += work.locally_skipped;
        self.document_end_project_fallbacks += work.project_fallbacks;
        add_elapsed(&mut self.document_end_elapsed, work.elapsed);

        self.document_end_candidate_index_lookups += work.candidate_index_lookups;
        self.document_end_candidate_index_build_bytes += work.candidate_index_build_bytes;
        add_elapsed(
            &mut self.document_end_candidate_elapsed,
            work.candidate_index_elapsed,
        );
        self.document_end_candidate_rescan_calls += work.candidate_rescan_calls;
        self.document_end_candidate_rescan_bytes += work.candidate_rescan_bytes;
        self.document_end_candidate_rescan_candidates += work.candidate_rescan_candidates;
        add_elapsed(
            &mut self.document_end_candidate_rescan_elapsed,
            work.candidate_rescan_elapsed,
        );

        self.document_end_protection_calls += work.protection_scan.calls;
        self.document_end_protection_full_replay_calls += work.protection_scan.full_replay_calls;
        self.document_end_protection_full_replay_bytes += work.protection_scan.full_replay_bytes;
        add_elapsed(
            &mut self.document_end_protection_full_replay_elapsed,
            work.protection_scan.full_replay_elapsed,
        );

        self.document_end_model_calls += work.model_scan.calls;
        self.document_end_model_full_replay_calls += work.model_scan.full_replay_calls;
        self.document_end_model_full_replay_bytes += work.model_scan.full_replay_bytes;
        add_elapsed(
            &mut self.document_end_model_full_replay_elapsed,
            work.model_scan.full_replay_elapsed,
        );
    }

    pub(super) fn record_export_index(
        &mut self,
        index: &crate::source_model::ProjectExportIndex,
        input_bytes: usize,
    ) {
        self.export_calls += 1;
        self.export_input_bytes += input_bytes;
        self.export_elapsed += index.last_export_elapsed;
        ReplaySummary::report_reader(index);
        let semantic_start = index.last_semantic_start();
        let available = input_bytes.saturating_sub(semantic_start);
        let traversed = index.last_semantic_span();
        let decision = self.replay.observe(index);
        self.export_lexed_bytes += index.last_lexed_bytes();
        self.export_resumed_prefix_bytes += semantic_start;
        self.export_semantic_replay_input_bytes += available;
        self.export_traversed_bytes += traversed;
        if semantic_start == 0 {
            self.export_full_replay_calls += 1;
        } else {
            self.export_checkpoint_hits += 1;
        }
        let (offset, reason) = index.progress.rejected.unwrap_or((0, "none"));
        let (raw_bytes, capacities, retired_tokens, window) = index.token_storage();
        let projection_bytes = capacities.iter().sum::<usize>();
        let [tokens, rebuilt, blocks, protected] = capacities;
        for (name, work) in ["raw", "projection"].into_iter().zip(index.storage_work()) {
            eprintln!(
                "trace: project-token-storage: partition={name}, resizes={}, relocations={}, copied-bytes={}, retired-bytes={}, resize-bound={}",
                work.resizes,
                work.relocations,
                work.copied_bytes,
                work.retired_bytes,
                work.resize_bound,
            );
        }
        eprintln!(
            "trace: project-projection: start={window}, tokens={tokens}, rebuilt={rebuilt}, blocks={blocks}, protected={protected}"
        );
        let memo = index.end_memo_status();
        let pending_at = index.progress.pending_at.unwrap_or(0);
        let progress = &index.progress;
        eprintln!(
            "trace: project-export-effects: suffix-verified-bytes={}, binding-hits={}, binding-misses={}, binding-writes={}, declaration-replays={}, reader-steps={}, reused-blocks={}, reused-bytes={}",
            progress.suffix_bytes,
            progress.binding_hits,
            progress.binding_misses,
            progress.binding_writes,
            progress.declaration_replays,
            progress.steps,
            progress.reused_blocks,
            progress.reused_bytes,
        );
        eprintln!(
            "trace: project-export-span: input={input_bytes}, resumed-prefix={semantic_start}, \
                available={available}, traversed={traversed}, decision={:?}, reader-steps={}, reject-at={offset}, reject={reason}, raw-capacity={raw_bytes}, projection-capacity={projection_bytes}, retired-tokens={retired_tokens}, end-memo={memo}, unresolved-at={pending_at}",
            decision, index.progress.steps,
        );
    }

    fn report(&self, root: &Path) {
        eprintln!(
            "trace: project-projection-retries: root={}, committed={}, declaration-bytes={}, previews={}, preview-declaration-bytes={}",
            root.display(),
            self.projection_retries,
            self.projection_retry_scanned,
            self.preview_retries,
            self.preview_retry_scanned,
        );
        eprintln!(
            "trace: project-passive-exports: root={}, blocks={}, bytes={}",
            root.display(),
            self.replay.reused_blocks,
            self.replay.reused_bytes,
        );
        eprintln!(
            "trace: project-segment-frontiers: root={}, probes={}, resumes={}, frozen-bytes={}",
            root.display(),
            self.segment_probes,
            self.segment_resumes,
            self.segment_frozen_bytes,
        );
        eprintln!(
            "trace: project-reader-batches: root={}, requests={}, input={}, visited={}, offers={}, compacted-input={}, failures={}, ahead-input={}, preview-visited={}, preview-lexed={}",
            root.display(),
            self.reader_batches,
            self.export_protection_input_bytes,
            self.reader_visited,
            self.reader_offers,
            self.reader_compacted_input,
            self.reader_failures,
            self.ahead_bytes,
            self.reader_preview_visited,
            self.reader_preview_lexed,
        );
        let traversal =
            self.enter_elapsed + self.resolve_elapsed + self.return_elapsed + self.finish_elapsed;
        eprintln!(
            "trace: project-traversal: root={}, enter-us={}, resolve-us={}, return-us={}, finish-us={}, outside-us={}",
            root.display(),
            self.enter_elapsed.as_micros(),
            self.resolve_elapsed.as_micros(),
            self.return_elapsed.as_micros(),
            self.finish_elapsed.as_micros(),
            self.elapsed.saturating_sub(traversal).as_micros(),
        );
        eprintln!(
            "trace: project-dependencies: root={}, graph-revision-hashed-bytes={}, export-revision-hashed-bytes={}, declaration-revision-hashed-bytes={}, boundary-input-bytes={}, export-raw-token-inputs={}, export-decisions={:?}, declaration-decisions={:?}",
            root.display(),
            self.graph_hashed_bytes,
            self.replay.revision_bytes,
            self.replay.declaration_hashed,
            self.replay.boundary_input,
            self.replay.raw_tokens,
            self.replay.decisions,
            self.replay.declarations,
        );
        if self.ahead_cuts > 0 {
            self.replay.ahead_inputs.report(root, "prediction");
            eprintln!(
                "trace: project-worker-sums: root={}, protection-us={}, inference-exclusive-us={}, export-events-us={}, batched-controls={}",
                root.display(),
                self.ahead_protection_us,
                self.ahead_inference_us,
                self.ahead_export_us,
                self.ahead_batched_controls,
            );
            eprintln!(
                "trace: project-replay: root={}, declaration-bytes={}, resumed-prefix-bytes={}, \
                    export-lexed-bytes={}, export-semantic-bytes={}, export-traversed-bytes={}",
                root.display(),
                self.ahead_declarations,
                self.ahead_resumed,
                self.ahead_lexed,
                self.ahead_interpreted,
                self.ahead_traversed,
            );
        }
        self.report_index(root);
        self.report_document_end(root);
    }

    fn report_index(&self, root: &Path) {
        let elapsed_ms = self.elapsed.as_secs_f64() * 1000.0;
        eprintln!(
            "trace: project-index: root={}, graphs={}, file-visits={}, files={}, \
                wall={elapsed_ms:.3} ms, source-bytes={}, append-calls={}, appended-bytes={}, \
                declaration-calls={}, declaration-input-bytes={}, declaration-scan-bytes={}, \
                protection-scan-bytes={}, declaration-incremental={}, declaration-full-scans={}, \
                declaration-cache-hits={}, declaration-ms={:.3}, projected-export-lexed-bytes={}, \
                export-calls={}, export-input-bytes={}, export-lexed-bytes={}, \
                export-resumed-prefix-bytes={}, export-semantic-replay-input-bytes={}, \
                export-traversed-bytes={}, export-checkpoint-hits={}, \
                export-full-replay-calls={}, export-protection-input-bytes={}, export-ahead-cuts={}, \
                export-ahead-protection-bytes={}, export-ahead-hits={}, loader-ahead-hits={}, \
                export-cache-hits={}, export-ms={:.3}, prefix-calls={}, prefix-previews={}, \
                prefix-suffix-bytes={}, prefix-ms={:.3}",
            root.display(),
            self.graphs,
            self.visits,
            self.files,
            self.source_bytes,
            self.append_calls,
            self.appended_bytes,
            self.declaration_calls,
            self.declaration_input_bytes,
            self.declaration_scan_bytes,
            self.protection_scan_bytes,
            self.declaration_incremental_calls,
            self.declaration_full_scans,
            self.declaration_cache_hits,
            self.declaration_elapsed.as_secs_f64() * 1000.0,
            self.projected_lexed_bytes,
            self.export_calls,
            self.export_input_bytes,
            self.export_lexed_bytes,
            self.export_resumed_prefix_bytes,
            self.export_semantic_replay_input_bytes,
            self.export_traversed_bytes,
            self.export_checkpoint_hits,
            self.export_full_replay_calls,
            self.export_protection_input_bytes + self.ahead_bytes,
            self.ahead_cuts,
            self.ahead_bytes,
            self.export_ahead_hits,
            self.loader_ahead_hits,
            self.export_cache_hits,
            self.export_elapsed.as_secs_f64() * 1000.0,
            self.prefix_calls,
            self.prefix_preview_calls,
            self.prefix_input_bytes,
            self.prefix_elapsed.as_secs_f64() * 1000.0,
        );
    }

    fn report_document_end(&self, root: &Path) {
        eprintln!(
            "trace: project-document-end: root={}, calls={}, indexed-candidates={}, locally-skipped={}, \
                project-fallbacks={}, elapsed={:.3} ms, candidate-index-lookups={}, \
                candidate-index-build-bytes={}, candidate-index-ms={:.3}, \
                candidate-rescan-calls={}, candidate-rescan-bytes={}, \
                candidate-rescan-candidates={}, candidate-rescan-ms={:.3}, \
                protection-calls={}, \
                protection-full-replay-calls={}, \
                protection-full-replay-bytes={}, protection-full-replay-ms={:.3}, \
                model-calls={}, model-full-replay-calls={}, \
                model-full-replay-bytes={}, model-full-replay-ms={:.3}, \
                comment-reads={}, comment-visited={}, comment-lexed={}",
            root.display(),
            self.document_end_calls,
            self.document_end_indexed_candidates,
            self.document_end_locally_skipped,
            self.document_end_project_fallbacks,
            self.document_end_elapsed.as_secs_f64() * 1000.0,
            self.document_end_candidate_index_lookups,
            self.document_end_candidate_index_build_bytes,
            self.document_end_candidate_elapsed.as_secs_f64() * 1000.0,
            self.document_end_candidate_rescan_calls,
            self.document_end_candidate_rescan_bytes,
            self.document_end_candidate_rescan_candidates,
            self.document_end_candidate_rescan_elapsed.as_secs_f64() * 1000.0,
            self.document_end_protection_calls,
            self.document_end_protection_full_replay_calls,
            self.document_end_protection_full_replay_bytes,
            self.document_end_protection_full_replay_elapsed
                .as_secs_f64()
                * 1000.0,
            self.document_end_model_calls,
            self.document_end_model_full_replay_calls,
            self.document_end_model_full_replay_bytes,
            self.document_end_model_full_replay_elapsed.as_secs_f64() * 1000.0,
            self.document_comment_reads,
            self.document_comment_visited,
            self.document_comment_lexed,
        );
    }
}

fn add_elapsed(total: &mut Duration, elapsed: Option<Duration>) {
    if let Some(elapsed) = elapsed {
        *total += elapsed;
    }
}

#[derive(Default)]
pub(super) struct ProjectReports(Mutex<BTreeMap<PathBuf, ProjectMetrics>>);

impl ProjectReports {
    pub(super) fn finish(&self, root: &Path, graph: &mut InputGraph) {
        let trace = graph
            .trace
            .take()
            .expect("tracing must be enabled before finishing a project report");
        debug_assert!(
            trace.stack.is_empty(),
            "project visits must finish before reporting {}",
            root.display()
        );
        let mut metrics = graph
            .metrics
            .take()
            .expect("a traced graph must have a metrics collector");
        metrics.graphs = 1;
        metrics.files += graph.files.len();
        metrics.visits = trace.visits;
        metrics.elapsed = trace.started.elapsed();
        metrics.source_bytes = graph.source.len();
        metrics.graph_hashed_bytes = graph
            .source
            .ledger
            .as_ref()
            .map_or(0, |_| graph.source.len());
        Self::report_readers(root, graph, &metrics);
        Self::report_loaders(root, graph, &metrics);
        self.0
            .lock()
            .expect("project reports may be incomplete after a writer panics")
            .entry(root.to_owned())
            .or_default()
            .accumulate(metrics);
    }

    fn report_readers(root: &Path, graph: &InputGraph, metrics: &ProjectMetrics) {
        if let Some(reader) = graph.projected_exports.as_deref() {
            let work = reader.protection_work();
            work.inputs.report(root, "projection");
            eprintln!(
                "trace: project-projection: root={}, input={}, visited={}, resumed={}, passes={}, pending={:?}",
                root.display(),
                work.signal_input,
                work.visited,
                work.resumed,
                work.passes,
                work.pending,
            );
        }
        let work = graph.export_index.protection_work();
        work.inputs.report(root, "primary");
        if let Some(phases) = work.phases {
            eprintln!(
                "trace: project-reader-phases: root={}, raw-probe-us={}, virtual-us={}, remap-us={}, inference-us={}, environment-replays={}, environment-replay-inclusive-us={}, probe-hits={}, structure-hits={}, environment-reuses={}, virtual-bytes-saved={}, replay-prefix-bytes={}, local-prefixes={}, prefix-fallbacks={}, translated-structure-us={}",
                root.display(),
                phases.raw_us,
                phases.virtual_us,
                phases.remap_us,
                phases.inference_us,
                phases.replays,
                phases.replay_us,
                phases.probe_hits,
                phases.structure_hits,
                phases.environment_reuses,
                phases.virtual_bytes_saved,
                phases.replay_prefix_bytes,
                phases.local_prefixes,
                phases.prefix_fallbacks,
                phases.translated_structure_us,
            );
        }
        eprintln!(
            "trace: project-reader-times: root={}, bindings-us={}, materialization-us={}, input-index-us={}, protection-us={}, projection-us={}",
            root.display(),
            metrics.replay.bindings.as_micros(),
            metrics.replay.materialize.as_micros(),
            work.input_time.as_micros(),
            work.protection_time.as_micros(),
            work.projection_time.as_micros(),
        );
        eprintln!(
            "trace: project-range-work: root={}, signal-input-bytes={}, projection-reused={}, projection-compared={}, projection-copied={}",
            root.display(),
            work.signal_input,
            work.projection_reused,
            work.projection_compared,
            work.projection_copied,
        );
        eprintln!(
            "trace: project-protection-reader: root={}, indexed-passes={}, loop-steps={}, passive-bytes={}, batched-controls={}, visited-bytes={}, resumed-bytes={}, exact={}, published={}, pending={:?}, at-frontier={}, binding-hits={}, verified-run-bytes={}, verified-run-hits={}",
            root.display(),
            work.passes,
            work.steps,
            work.passive_bytes,
            work.batched_controls,
            work.visited,
            work.resumed,
            work.exact,
            work.published,
            work.pending,
            graph.export_index.protection_at_frontier(),
            work.binding_hits,
            work.verified_run_bytes,
            work.verified_run_hits,
        );
        if work.mapped_hashed != 0 {
            eprintln!(
                "trace: project-translated-reader: root={}, hashed={}, visited={}, verified-run-bytes={}, resumed-bytes={}",
                root.display(),
                work.mapped_hashed,
                work.mapped_visited,
                work.mapped_reused,
                work.mapped_resumed,
            );
        }
    }

    fn report_loaders(root: &Path, graph: &InputGraph, metrics: &ProjectMetrics) {
        eprintln!(
            "trace: project-tape: root={}, capacity={}, projection={}, peak-at-append={}, shared={}, fork-copy={}",
            root.display(),
            graph.source.full.capacity(),
            graph.source.projection.get().map_or(0, String::capacity),
            metrics.peak_tape_capacity,
            metrics.prediction_shared_bytes,
            metrics.prediction_copy_bytes,
        );
        eprintln!(
            "trace: project-dynamic: root={}, reads={}, visited={}, lexed={}, rebuilds={}, rebuilt-bytes={}, resumed-bytes={}, inherited-requests={}, inherited-visited={}",
            root.display(),
            metrics.dynamic_reads,
            metrics.dynamic_visited,
            metrics.dynamic_lexed,
            metrics.dynamic_rebuilds,
            metrics.dynamic_rebuilt_bytes,
            metrics.dynamic_resume_bytes,
            metrics.inherited_requests,
            metrics.inherited_visited,
        );
        eprintln!(
            "trace: project-loader-cursor: root={}, reads={}, hashed={}, visited={}, lexed={}, layout-input={}, rewinds={}, layout-resumes={}, layout-fallbacks={}",
            root.display(),
            metrics.local_reads,
            metrics.local_hashed,
            metrics.local_visited,
            metrics.local_lexed,
            metrics.local_layout,
            metrics.local_rewinds,
            metrics.local_resumed,
            metrics.local_fallback,
        );
        eprintln!(
            "trace: project-raw-boundary: root={}, requests={}, protection-visited={}, boundary-input={}",
            root.display(),
            metrics.raw_boundary_requests,
            metrics.raw_boundary_visited,
            metrics.raw_boundary_input,
        );
    }

    pub(super) fn report(&self) {
        let reports = std::mem::take(
            &mut *self
                .0
                .lock()
                .expect("project reports may be incomplete after a writer panics"),
        );
        for (root, metrics) in reports {
            metrics.report(&root);
        }
    }
}

struct Visit {
    started: Instant,
    children: Duration,
    source: usize,
    inference: usize,
}

pub(super) struct ProjectTrace {
    started: Instant,
    stack: Vec<Visit>,
    visits: usize,
}

impl ProjectTrace {
    pub(super) fn new() -> Self {
        Self {
            started: Instant::now(),
            stack: Vec::new(),
            visits: 0,
        }
    }
}

impl InputGraph {
    pub(super) fn trace_enter(&mut self) {
        if let Some(trace) = &mut self.trace {
            trace.stack.push(Visit {
                started: Instant::now(),
                children: Duration::ZERO,
                source: self.source.len(),
                inference: self.source.inference_len(),
            });
        }
    }

    pub(super) fn trace_exit(&mut self, path: &Path, file_bytes: usize) {
        if let Some(trace) = &mut self.trace {
            let depth = trace.stack.len();
            let visit = trace.stack.pop().expect("entered project file");
            let inclusive = visit.started.elapsed();
            if let Some(parent) = trace.stack.last_mut() {
                parent.children += inclusive;
            }
            trace.visits += 1;
            eprintln!(
                "trace: project-file: path={}, depth={depth}, file-bytes={file_bytes}, \
                    source={:?}, inference={:?}, own-ms={:.3}, inclusive-ms={:.3}",
                path.display(),
                visit.source..self.source.len(),
                visit.inference..self.source.inference_len(),
                inclusive.saturating_sub(visit.children).as_secs_f64() * 1000.0,
                inclusive.as_secs_f64() * 1000.0,
            );
        }
    }
}
