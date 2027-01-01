//! Work counters for project-level document-end detection and validation.
//!
//! Callers create and return this value only when project tracing is enabled.
//! Timing is supplied by the caller so trace-off paths do not read a clock.

use std::time::Duration;

/// Counts full project-prefix scans in one stage.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DocumentEndScanWork {
    pub(crate) calls: usize,
    pub(crate) full_replay_calls: usize,
    pub(crate) full_replay_bytes: usize,
    pub(crate) elapsed: Option<Duration>,
    pub(crate) full_replay_elapsed: Option<Duration>,
}

impl DocumentEndScanWork {
    pub(crate) fn record_full_replay(&mut self, bytes: usize, elapsed: Option<Duration>) {
        self.calls += 1;
        self.full_replay_calls += 1;
        self.full_replay_bytes += bytes;
        add_elapsed(&mut self.full_replay_elapsed, elapsed);
        add_elapsed(&mut self.elapsed, elapsed);
    }
}

/// Per-call work returned from the project document-end detection path.
///
/// `calls` counts `InputFrame` checks. `indexed_candidates` counts candidates
/// selected from the file-local index. `locally_skipped` counts candidates
/// rejected as protected before model analysis. `project_fallbacks` counts
/// candidate batches that needed project-prefix model analysis. Candidate
/// rescans are counted separately because they inspect an expanded project
/// prefix rather than the file-local index. Full-replay bytes are cumulative
/// prefix input.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DocumentEndWork {
    pub(crate) calls: usize,
    pub(crate) indexed_candidates: usize,
    pub(crate) locally_skipped: usize,
    pub(crate) project_fallbacks: usize,
    pub(crate) elapsed: Option<Duration>,
    pub(crate) candidate_index_lookups: usize,
    pub(crate) candidate_index_build_bytes: usize,
    pub(crate) candidate_index_elapsed: Option<Duration>,
    pub(crate) candidate_rescan_calls: usize,
    pub(crate) candidate_rescan_bytes: usize,
    pub(crate) candidate_rescan_candidates: usize,
    pub(crate) candidate_rescan_elapsed: Option<Duration>,
    pub(crate) protection_scan: DocumentEndScanWork,
    pub(crate) model_scan: DocumentEndScanWork,
}

impl DocumentEndWork {
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn record_call(&mut self, elapsed: Option<Duration>) {
        self.calls += 1;
        add_elapsed(&mut self.elapsed, elapsed);
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn record_candidate_scan(
        &mut self,
        index_build_bytes: usize,
        candidates: usize,
        elapsed: Option<Duration>,
    ) {
        self.indexed_candidates += candidates;
        self.candidate_index_lookups += 1;
        self.candidate_index_build_bytes += index_build_bytes;
        add_elapsed(&mut self.candidate_index_elapsed, elapsed);
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn record_candidate_rescan(
        &mut self,
        bytes: usize,
        candidates: usize,
        elapsed: Option<Duration>,
    ) {
        self.candidate_rescan_calls += 1;
        self.candidate_rescan_bytes += bytes;
        self.candidate_rescan_candidates += candidates;
        add_elapsed(&mut self.candidate_rescan_elapsed, elapsed);
    }

    pub(crate) const fn record_local_skip(&mut self, candidates: usize) {
        self.locally_skipped += candidates;
    }

    pub(crate) const fn record_project_fallback(&mut self) {
        self.project_fallbacks += 1;
    }

    pub(crate) fn record_protection_scan(&mut self, bytes: usize, elapsed: Option<Duration>) {
        self.protection_scan.record_full_replay(bytes, elapsed);
    }

    pub(crate) fn record_model_scan(&mut self, bytes: usize, elapsed: Option<Duration>) {
        self.model_scan.record_full_replay(bytes, elapsed);
    }
}

fn add_elapsed(total: &mut Option<Duration>, elapsed: Option<Duration>) {
    if let Some(elapsed) = elapsed {
        *total = Some(total.unwrap_or_default() + elapsed);
    }
}
