use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::layout::document_trace::DocumentEndWork;

use super::InputGraph;

macro_rules! project_metrics {
    ($($name:ident: $ty:ty),+ $(,)?) => {
        #[derive(Default)]
        pub(super) struct ProjectMetrics {
            $(pub(super) $name: $ty),+
        }

        impl ProjectMetrics {
            fn accumulate(&mut self, graph: Self) {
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
    source_bytes: usize,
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
    alias_lexed_bytes: usize,
    export_calls: usize,
    export_input_bytes: usize,
    export_lexed_bytes: usize,
    export_resumed_prefix_bytes: usize,
    export_semantic_replay_input_bytes: usize,
    export_checkpoint_hits: usize,
    export_full_replay_calls: usize,
    export_protection_input_bytes: usize,
    ahead_cuts: usize,
    ahead_bytes: usize,
    export_ahead_hits: usize,
    loader_ahead_hits: usize,
    export_elapsed: Duration,
    export_cache_hits: usize,
    prefix_calls: usize,
    prefix_preview_calls: usize,
    prefix_input_bytes: usize,
    prefix_elapsed: Duration,
    document_end_calls: usize,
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
    pub(super) fn record_document_end(&mut self, work: DocumentEndWork) {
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
        let semantic_start = index.last_semantic_start();
        self.export_lexed_bytes += index.last_lexed_bytes();
        self.export_resumed_prefix_bytes += semantic_start;
        self.export_semantic_replay_input_bytes += input_bytes.saturating_sub(semantic_start);
        self.export_checkpoint_hits += if semantic_start > 0 { 1 } else { 0 };
        self.export_full_replay_calls += if semantic_start == 0 { 1 } else { 0 };
    }

    fn report(&self, root: &Path) {
        let elapsed_ms = self.elapsed.as_secs_f64() * 1000.0;
        eprintln!(
            "trace: project-index: root={}, graphs={}, file-visits={}, files={}, \
                wall={elapsed_ms:.3} ms, source-bytes={}, append-calls={}, appended-bytes={}, \
                declaration-calls={}, declaration-input-bytes={}, declaration-scan-bytes={}, \
                protection-scan-bytes={}, declaration-incremental={}, declaration-full-scans={}, \
                declaration-cache-hits={}, declaration-ms={:.3}, alias-index-lexed-bytes={}, \
                export-calls={}, export-input-bytes={}, export-lexed-bytes={}, \
                export-resumed-prefix-bytes={}, export-semantic-replay-input-bytes={}, \
                export-checkpoint-hits={}, \
                export-full-replay-calls={}, export-protection-input-bytes={}, export-ahead-cuts={}, \
                export-ahead-protection-bytes={}, export-ahead-hits={}, loader-ahead-hits={}, \
                export-cache-hits={}, export-ms={:.3}, prefix-calls={}, prefix-previews={}, \
                prefix-suffix-bytes={}, prefix-ms={:.3}, index-ms={elapsed_ms:.3}",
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
            self.alias_lexed_bytes,
            self.export_calls,
            self.export_input_bytes,
            self.export_lexed_bytes,
            self.export_resumed_prefix_bytes,
            self.export_semantic_replay_input_bytes,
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
                model-full-replay-bytes={}, model-full-replay-ms={:.3}",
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
        metrics.alias_lexed_bytes = graph.alias_index.total_lexed_bytes();
        if let Some(run) = &graph.protection_run {
            (metrics.ahead_cuts, metrics.ahead_bytes) = run.scanned();
        }
        self.0
            .lock()
            .expect("project reports may be incomplete after a writer panics")
            .entry(root.to_owned())
            .or_default()
            .accumulate(metrics);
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
