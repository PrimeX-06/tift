use super::{
    Arc, Declaration, ExportCheckpoint, ExportExecution, Range, ReaderSettings, SourceRevision,
    TokenView, export_effects, syntax,
};

const RANGE_BLOCK: usize = 256;

impl crate::source::dependencies::HistoricalCheckpoint for ExportCheckpoint {
    fn same_input(&self, other: &Self) -> bool {
        self.proof.revision == other.proof.revision
            && self.semantic_settings == other.semantic_settings
    }

    fn estimated_bytes(&self) -> usize {
        size_of::<Self>()
            .saturating_sub(size_of::<ExportExecution>())
            .saturating_add(self.execution.estimated_bytes())
            .saturating_add(self.proof.ranges.directory_bytes())
            .saturating_add(
                self.proof
                    .ranges
                    .count
                    .saturating_mul(size_of::<Range<usize>>()),
            )
    }
}

impl ExportExecution {
    pub(super) fn estimated_bytes(&self) -> usize {
        let bindings = self
            .bindings
            .capacity()
            .saturating_mul(size_of::<(String, super::Binding)>());
        let scopes = self
            .scopes
            .capacity()
            .saturating_mul(size_of::<super::BindingScope>());
        let conditions = self
            .conditions
            .capacity()
            .saturating_mul(size_of::<super::ExportCondition>());
        let undo = self
            .scopes
            .iter()
            .map(|scope| scope.previous.capacity() * size_of::<(String, Option<super::Binding>)>())
            .sum::<usize>();
        let branches = self
            .conditions
            .iter()
            .map(|(_, ranges, _)| ranges.capacity() * size_of::<Range<usize>>())
            .sum::<usize>();
        let proofs = self
            .conditional_proofs
            .values()
            .map(|names| {
                names.capacity() * size_of::<(String, Vec<super::BranchWrite>)>()
                    + names
                        .iter()
                        .map(|(name, writes)| {
                            name.capacity() + writes.capacity() * size_of::<super::BranchWrite>()
                        })
                        .sum::<usize>()
            })
            .sum::<usize>();
        size_of::<Self>()
            .saturating_add(proofs)
            .saturating_add(undo)
            .saturating_add(branches)
            .saturating_add(self.document_class.as_ref().map_or(0, String::capacity))
            .saturating_add(bindings)
            .saturating_add(scopes)
            .saturating_add(conditions)
    }
}

type RangeBlock = Arc<[Range<usize>]>;
const BLOCKS_PER_PAGE: usize = 64;

struct RangePage {
    previous: Option<Arc<Self>>,
    first: usize,
    entries: Box<[RangeBlock]>,
}

impl std::ops::Index<usize> for RangePage {
    type Output = RangeBlock;

    fn index(&self, block: usize) -> &Self::Output {
        let mut page = self;
        while block < page.first {
            page = page.previous.as_deref().expect("contiguous range pages");
        }
        &page.entries[block - page.first]
    }
}

#[derive(Clone)]
struct RangePrefix {
    blocks: Arc<RangePage>,
    count: usize,
}

impl RangePrefix {
    fn extend(previous: Option<&Self>, ranges: &[Range<usize>]) -> Self {
        if let Some(prefix) = previous
            && prefix.count == ranges.len()
        {
            return prefix.clone();
        }
        let full = previous.map_or(0, |prefix| prefix.count / RANGE_BLOCK);
        let mut first = full - full % BLOCKS_PER_PAGE;
        let mut pages = None;
        let mut entries = Vec::new();
        if let Some(prefix) = previous {
            debug_assert!(prefix.count < ranges.len());
            let tail = &prefix.blocks;
            if tail.first == first {
                pages.clone_from(&tail.previous);
                entries.extend_from_slice(&tail.entries[..full - first]);
            } else {
                debug_assert_eq!(tail.first + BLOCKS_PER_PAGE, first);
                pages = Some(Arc::clone(tail));
            }
        }
        for chunk in ranges[full * RANGE_BLOCK..].chunks(RANGE_BLOCK) {
            if entries.len() == BLOCKS_PER_PAGE {
                pages = Some(Arc::new(RangePage {
                    previous: pages,
                    first,
                    entries: std::mem::take(&mut entries).into_boxed_slice(),
                }));
                first += BLOCKS_PER_PAGE;
            }
            entries.push(Arc::from(chunk));
        }
        Self {
            blocks: Arc::new(RangePage {
                previous: pages,
                first,
                entries: entries.into_boxed_slice(),
            }),
            count: ranges.len(),
        }
    }

    fn directory_bytes(&self) -> usize {
        let blocks = self.count.div_ceil(RANGE_BLOCK);
        let pages = blocks.div_ceil(BLOCKS_PER_PAGE).max(1);
        blocks
            .saturating_mul(size_of::<RangeBlock>())
            .saturating_add(pages.saturating_mul(size_of::<RangePage>()))
    }

    fn matches(&self, ranges: &[Range<usize>]) -> bool {
        if self.count != ranges.len() {
            return false;
        }
        let mut current = Some(self.blocks.as_ref());
        while let Some(page) = current {
            let offset = page.first * RANGE_BLOCK;
            if !page
                .entries
                .iter()
                .zip(ranges[offset..].chunks(RANGE_BLOCK))
                .all(|(block, part)| block.as_ref() == part)
            {
                return false;
            }
            current = page.previous.as_deref();
        }
        true
    }
}

pub(super) struct PrefixProof {
    revision: SourceRevision,
    hasher: blake3::Hasher,
    ranges: RangePrefix,
}

impl PrefixProof {
    pub(super) fn matches_revision(&self, revision: SourceRevision) -> bool {
        self.revision == revision
    }

    pub(super) fn matches_ranges(&self, ranges: &[Range<usize>]) -> bool {
        self.ranges
            .matches(&ranges[..ranges.partition_point(|range| range.start < self.revision.end)])
    }
}

impl crate::source::dependencies::Checkpoints<ExportCheckpoint> {
    pub(super) fn verified_prefixes(
        &self,
        source: &str,
        revision: SourceRevision,
        proof_bytes: &mut usize,
    ) -> u32 {
        use crate::source::dependencies::{HISTORY_LIMIT, RevisionScan};
        let mut candidates = [None; HISTORY_LIMIT + 1];
        let history = self.earlier();
        for (slot, (saved, _)) in history.iter().enumerate() {
            candidates[slot] = Some((saved.proof.revision, slot));
        }
        if let Some(active) = self.as_ref() {
            candidates[history.len()] = Some((active.proof.revision, history.len()));
        }
        candidates.sort_unstable_by_key(|entry| entry.map(|(saved, _)| saved.end));
        let mut scan = RevisionScan::new(source, None);
        let mut matches = 0;
        for (saved, slot) in candidates.into_iter().flatten() {
            let valid = if saved.end == revision.end {
                saved == revision
            } else {
                scan.matches(saved, proof_bytes)
            };
            if valid {
                matches |= 1 << slot;
            }
        }
        matches
    }
}

#[derive(Default)]
pub(super) struct PassiveBlocks {
    blocks: Vec<PassiveBlock>,
    reads: Vec<u32>,
}

struct PassiveBlock {
    tokens: Range<u32>,
    reads: Range<u32>,
}

impl PassiveBlocks {
    pub(super) fn truncate(&mut self, keep: usize) {
        self.blocks.truncate(
            self.blocks
                .partition_point(|block| block.tokens.end as usize <= keep),
        );
        self.reads
            .truncate(self.blocks.last().map_or(0, |last| last.reads.end as usize));
    }

    pub(super) fn schedule(&mut self, from: usize) -> PassiveSchedule<'_> {
        let next = self
            .blocks
            .partition_point(|block| block.tokens.end as usize <= from);
        PassiveSchedule {
            first_new: self.blocks.len(),
            saved: self,
            next,
            draft: PassiveDraft::default(),
        }
    }
}

#[derive(Default)]
struct PassiveDraft {
    first: usize,
    next: usize,
    depth: usize,
    closed: usize,
    closed_reads: usize,
    reads: Vec<u32>,
}

pub(super) struct PassiveSchedule<'a> {
    saved: &'a mut PassiveBlocks,
    first_new: usize,
    next: usize,
    draft: PassiveDraft,
}

impl PassiveSchedule<'_> {
    pub(super) fn replay(
        &mut self,
        at: usize,
        limit: usize,
        mut valid: impl FnMut(usize) -> bool,
    ) -> Option<usize> {
        while self.next < self.first_new {
            let block = &self.saved.blocks[self.next];
            if block.tokens.start as usize > at {
                break;
            }
            self.next += 1;
            if block.tokens.start as usize == at && block.tokens.end as usize <= limit {
                let reads = block.reads.start as usize..block.reads.end as usize;
                return self.saved.reads[reads]
                    .iter()
                    .all(|&index| valid(index as usize))
                    .then_some(block.tokens.end as usize);
            }
        }
        None
    }

    pub(super) fn observe<'source>(
        &mut self,
        at: usize,
        next: usize,
        kind: super::SourceTokenKind,
        name: impl Fn(usize) -> &'source str,
    ) {
        if self
            .saved
            .blocks
            .last()
            .is_some_and(|block| at < block.tokens.end as usize)
            || u32::try_from(next).is_err()
            || self.saved.blocks.len() >= 4096
        {
            return;
        }
        if self.draft.next != at
            || self.draft.reads.len() >= 16
            || at.saturating_sub(self.draft.first) >= 256
        {
            self.flush();
            self.draft.first = at;
        }
        let draft = &mut self.draft;
        match kind {
            super::SourceTokenKind::OpenGroup if next == at + 1 => draft.depth += 1,
            super::SourceTokenKind::CloseGroup if draft.depth == 0 => {
                self.flush();
                return;
            }
            super::SourceTokenKind::CloseGroup => draft.depth -= 1,
            super::SourceTokenKind::Control => {
                let current = name(at);
                if !draft
                    .reads
                    .iter()
                    .any(|&index| name(index as usize) == current)
                {
                    draft
                        .reads
                        .push(u32::try_from(at).expect("read precedes the checked block end"));
                }
            }
            _ => (),
        }
        draft.next = next;
        if draft.depth == 0 {
            draft.closed = next;
            draft.closed_reads = draft.reads.len();
        }
    }

    pub(super) fn flush(&mut self) {
        let draft = &mut self.draft;
        if draft.closed.saturating_sub(draft.first) >= 12 && self.saved.blocks.len() < 4096 {
            let start = u32::try_from(self.saved.reads.len()).expect("bounded passive read count");
            self.saved
                .reads
                .extend_from_slice(&draft.reads[..draft.closed_reads]);
            self.saved.blocks.push(PassiveBlock {
                tokens: u32::try_from(draft.first).expect("checked block start")
                    ..u32::try_from(draft.closed).expect("checked block end"),
                reads: start
                    ..u32::try_from(self.saved.reads.len()).expect("bounded passive read count"),
            });
        }
        let mut reads = std::mem::take(&mut draft.reads);
        reads.clear();
        *draft = PassiveDraft {
            reads,
            ..PassiveDraft::default()
        };
    }
}

#[derive(Default)]
pub struct ExportProgress {
    pub(super) execution: Option<Box<ExportExecution>>,
    pub(super) checkpointing: bool,
    pub(super) read_through: usize,
    pub(super) closed_declaration: Option<usize>,
    pub(super) verified_execution: bool,
    pub(super) stop_after: usize,
    pub(super) stopped: bool,
    pub(super) pending: Option<&'static str>,
    pub(crate) pending_at: Option<usize>,
    pub(crate) end: usize,
    pub(crate) steps: usize,
    pub(crate) reused_bytes: usize,
    pub(crate) reused_blocks: usize,
    pub(crate) suffix_bytes: usize,
    pub(crate) binding_hits: usize,
    pub(crate) binding_misses: usize,
    pub(crate) binding_writes: usize,
    pub(crate) declaration_replays: usize,
    pub(crate) rejected: Option<(usize, &'static str)>,
}

impl ExportProgress {
    pub(super) fn suspend(&mut self, offset: usize, reason: &'static str) {
        if self.pending_at.is_none_or(|prior| offset < prior) {
            self.pending_at = Some(offset);
            self.pending = Some(reason);
        }
    }

    pub(super) const fn can_checkpoint(&self) -> bool {
        self.checkpointing && self.pending.is_none() && self.rejected.is_none()
    }

    pub(super) fn reject(&mut self, offset: usize, reason: &'static str) {
        self.rejected.get_or_insert((offset, reason));
    }
}

pub(super) struct ExportResume {
    pub(super) end: usize,
    pub(super) execution: Box<ExportExecution>,
    pub(super) proof_through: Option<usize>,
}

pub(super) struct ExportJournal<'a> {
    pub(super) effects: &'a mut export_effects::Effects,
    pub(super) settings: Arc<ReaderSettings>,
    pub(super) resume: Option<ExportResume>,
    pub(super) capture: bool,
    pub(super) barrier: Option<(usize, &'static str)>,
    pub(super) checkpoints: &'a mut crate::source::dependencies::Checkpoints<ExportCheckpoint>,
    pub(super) proof_bytes: &'a mut usize,
    pub(super) ranges: &'a [Range<usize>],
}

impl ExportJournal<'_> {
    pub(super) fn proof(&mut self, source: &str, end: usize) -> PrefixProof {
        let previous = self.checkpoints.as_ref().map(|prior| &prior.proof);
        let (start, mut hasher) = previous.map_or_else(
            || (0, blake3::Hasher::new()),
            |prior| (prior.revision.end, prior.hasher.clone()),
        );
        hasher.update(&source.as_bytes()[start..end]);
        *self.proof_bytes += end - start;
        let count = self.ranges.partition_point(|range| range.start < end);
        PrefixProof {
            revision: SourceRevision {
                end,
                digest: hasher.finalize(),
            },
            hasher,
            ranges: RangePrefix::extend(previous.map(|proof| &proof.ranges), &self.ranges[..count]),
        }
    }
}

impl ExportCheckpoint {
    pub(super) fn plain_environment(
        alias: &super::EnvironmentAlias,
        scopes: &[super::BindingScope],
        bindings: &super::HashMap<String, super::Binding>,
        config: &super::Config,
    ) -> bool {
        let name = alias.environment.as_str();
        if name.contains('^')
            || name == "document"
            || !alias.begin
                && scopes.last().and_then(|scope| scope.environment.as_deref()) != Some(name)
            || config.syntax.environment_arguments.contains_key(name)
            || bindings.contains_key(&format!("environment:{name}"))
        {
            return false;
        }
        let available =
            |key: &str| !bindings.contains_key(key) && !config.syntax.commands.contains_key(key);
        available(name) && available(&format!("end{name}"))
    }

    pub(super) fn literal_definition_limit(
        source: &str,
        end: usize,
        tokens: TokenView<'_>,
        first: usize,
        available: impl Fn(&str) -> bool,
    ) -> Option<usize> {
        let primitive = super::next(tokens, first);
        let command = tokens.get(primitive)?;
        let (name @ ("def" | "gdef"), after) = command.control(source)? else {
            return None;
        };
        let target = tokens.get(super::next(tokens, primitive + 1))?;
        let ("csname", start) = target.control(source)? else {
            return None;
        };
        if command.span.start != crate::trivia::skip(source, end)
            || target.span.start != crate::trivia::skip(source, after)
            || !syntax::expansion_precedes(source, command.span.start)
            || ![name, "csname", "endcsname"].into_iter().all(available)
        {
            return None;
        }
        let (_, close, finish) = syntax::literal_definition_header(source, start)?;
        let terminator = tokens
            .iter_from(primitive + 2)
            .find(|token| token.span.end > close)?;
        (terminator.span.start == close
            && terminator.control(source) == Some(("endcsname", finish)))
        .then_some(finish + 1)
    }

    pub(super) fn unbraced_replacement_end(
        source: &str,
        end: usize,
        tokens: TokenView<'_>,
        first: usize,
        available: impl Fn(&str) -> bool,
    ) -> Option<usize> {
        let mut cursor = end;
        let mut index = first;
        for _ in 0..2 {
            let start = crate::trivia::skip(source, cursor);
            index = super::next(tokens, index);
            let token = tokens.get(index)?;
            let (name, finish) = token.control(source)?;
            if token.span.start != start
                || syntax::command_at(source, start) != Some((name, finish))
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphabetic() || byte == b'@')
                || syntax::project_export_reader(name)
                || syntax::builtin_condition_command(name)
                || !available(name)
            {
                return None;
            }
            cursor = finish;
            index += 1;
        }
        source
            .as_bytes()
            .get(cursor)?
            .is_ascii_whitespace()
            .then_some(cursor + 1)
    }

    pub(super) fn settled_read(
        source: &str,
        start: usize,
        name: &str,
        end: usize,
        complete_operand: impl FnOnce() -> bool,
    ) -> bool {
        match name {
            "input" | "include" => {
                let operand = crate::trivia::skip(source, end);
                if source.as_bytes().get(operand) == Some(&b'{') {
                    return syntax::balanced_end(source, operand, b'{', b'}').is_some();
                }
                source[operand..]
                    .contains(|character: char| character.is_whitespace() || character == '%')
            }
            "let" => syntax::let_declaration_end(source, name, end).is_some(),
            "futurelet" => false,
            "newcolumntype" | "renewcolumntype" => {
                crate::alignment::column_declaration(source, end).is_some()
            }
            "NewCommandCopy" | "RenewCommandCopy" | "DeclareCommandCopy" => {
                syntax::command_copy(source, name, end).is_some()
            }
            "newlength" => complete_operand(),
            _ if syntax::project_loader(name) => complete_operand(),
            _ => {
                syntax::source_command_declaration(source, start, name, end).is_some()
                    || syntax::source_environment_declaration(source, start, name, end).is_some()
            }
        }
    }

    pub(super) fn operand_limit(source: &str, name: &str, end: usize) -> Option<usize> {
        if let Some(signature) = syntax::arguments::fixed_reader_signature(name) {
            return syntax::arguments::braced_reader_end(source, end, signature);
        }
        match name {
            "csname" | "endcsname" | "foreach" | "protected@edef" | "protected@xdef" | "begin"
            | "end" | "newlength" | "newif" | "Vbreak" | "catcode" | "expandafter" | "string"
            | "noexpand" | "detokenize" | "showtokens" | "unless" => None,
            _ if syntax::project_export_reader(name)
                || syntax::fixed_command_factory_signature(name).is_some()
                || crate::expl3_semantics::definition_variant(name).is_some() =>
            {
                None
            }
            _ => {
                let mut cursor = end;
                loop {
                    let start = crate::trivia::skip(source, cursor);
                    let Some(&open) = source.as_bytes().get(start) else {
                        return Some(cursor);
                    };
                    let close = match open {
                        b'[' => b']',
                        b'{' => b'}',
                        _ => return Some(cursor),
                    };
                    cursor = syntax::balanced_end(source, start, open, close)?;
                }
            }
        }
    }

    fn unproven_gap(gap: &str) -> Option<usize> {
        let bytes = gap.as_bytes();
        let mut cursor = 0;
        while let Some(at) = memchr::memchr3(b'\\', b'%', b'^', &bytes[cursor..]) {
            cursor += at;
            match bytes[cursor] {
                b'%' => {
                    let Some(end) = memchr::memchr(b'\n', &bytes[cursor..]) else {
                        return Some(cursor);
                    };
                    cursor += end + 1;
                }
                b'^' if bytes.get(cursor + 1) != Some(&b'^') => cursor += 1,
                _ => return Some(cursor),
            }
        }
        None
    }

    pub(super) fn environment_limit(source: &str, finish: usize) -> Option<usize> {
        match source.as_bytes().get(finish.checked_sub(1)?)? {
            b']' => Some(finish),
            b'}' => {
                let next = crate::trivia::skip(source, finish);
                let following = source.get(next..)?.chars().next()?;
                (following != '[').then_some(next + following.len_utf8())
            }
            _ => None,
        }
    }

    pub(super) fn advance(
        source: &str,
        frontier: &mut usize,
        consumed: &Range<usize>,
        progress: &mut ExportProgress,
    ) {
        if *frontier > consumed.start {
            progress.reject(consumed.start, "overlap");
            return;
        }
        if let Some(offset) = Self::unproven_gap(&source[*frontier..consumed.start]) {
            progress.reject(*frontier + offset, "unproven-gap");
            return;
        }
        *frontier = consumed.end;
    }

    pub(super) fn closed(declaration: &Declaration, name: &str, source: &str) -> bool {
        let span = &declaration.span;
        matches!(
            name.trim_end_matches('*'),
            "def"
                | "gdef"
                | "edef"
                | "xdef"
                | "newcommand"
                | "renewcommand"
                | "providecommand"
                | "@namedef"
                | "DeclareMathOperator"
                | "DeclareRobustCommand"
                | "NewDocumentCommand"
                | "RenewDocumentCommand"
                | "ProvideDocumentCommand"
                | "DeclareDocumentCommand"
        ) && declaration.body.end.checked_add(1) == Some(span.end)
            && source.as_bytes().get(declaration.body.end) == Some(&b'}')
    }
}
