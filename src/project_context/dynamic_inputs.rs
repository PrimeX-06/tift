use super::{Config, ProjectMetrics, SourceRevision};

use crate::source_model::ProjectExportIndex;
use std::sync::Arc;

struct ExpansionFrontier {
    revision: SourceRevision,
    committed: bool,
}

#[derive(Default)]
pub(super) struct DynamicInputs {
    pub(super) exports: ProjectExportIndex,
    pub(super) projected_exports: Option<Box<ProjectExportIndex>>,

    previous: Option<ExpansionFrontier>,
    pub(super) track_reads: bool,
    pub(super) reads: Option<Vec<String>>,
}

impl DynamicInputs {
    pub(super) const fn commit(&mut self, end: usize) {
        if let Some(saved) = &mut self.previous
            && saved.revision.end == end
        {
            saved.committed = true;
        }
    }

    pub(super) fn seeded(graph: &super::InputGraph) -> Box<Self> {
        let mut state = Box::<Self>::default();
        state.exports =
            ProjectExportIndex::default().with_seed(graph.export_index.seed(), graph.source.len());
        state
    }

    pub(super) fn expand(
        &mut self,
        source: &str,
        revision: SourceRevision,
        expression: &str,
        base: &Config,
        options: &Config,
        metrics: Option<&mut ProjectMetrics>,
    ) -> Option<String> {
        let mut reads = self.reads.take().unwrap_or_default();
        reads.clear();
        let saved = self.previous.take().filter(|saved| {
            let old = saved.revision;
            old == revision
                || old.end < revision.end
                    && source.is_char_boundary(old.end)
                    && (saved.committed || old.suffix(source).is_some())
        });
        let previous = saved.as_ref().map(|saved| saved.revision);
        let settled = self
            .exports
            .input
            .literal_protection(source, revision, options);
        let mut metrics = metrics;
        if let Some(work) = &mut metrics {
            work.dynamic_reads += 1;
        }
        let ranges = if let Some(ranges) = settled {
            ranges
        } else {
            let visited = self.exports.protection_work().visited;
            let result = self
                .exports
                .input
                .read_literal(source, options, None, previous, revision)
                .map(|batch| Arc::clone(&batch.output.ranges));
            if let Some(work) = &mut metrics {
                work.dynamic_visited += self.exports.protection_work().visited - visited;
                work.dynamic_lexed += self.exports.last_lexed_bytes();
            }
            result.ok()?
        };
        let (index, resumed) = self
            .exports
            .literal_execution(source, revision, previous, base, &ranges);
        if let Some(work) = metrics {
            if let Some(start) = resumed {
                work.dynamic_resume_bytes += source.len() - start;
            } else {
                work.dynamic_rebuilds += 1;
                work.dynamic_rebuilt_bytes += source.len();
            }
        }
        let result = if self.track_reads {
            index.expand_observed(expression, revision.end, &mut |name| {
                if reads.len() <= 4096 {
                    reads.push(name.to_owned());
                }
            })
        } else {
            index.expand(expression, revision.end)
        };
        if !reads.is_empty() && reads.len() <= 4096 {
            self.reads = Some(reads);
        }
        self.previous = Some(ExpansionFrontier {
            revision,
            committed: false,
        });
        result.filter(|name| !name.is_empty() && !name.contains(['\\', '{', '}', '%', '#']))
    }
}
