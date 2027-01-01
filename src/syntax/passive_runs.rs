const LONG: u8 = 254;
const BLOCKED: u8 = 255;

#[derive(Clone, Default)]
pub(super) struct PassiveRuns {
    segments: Vec<(usize, std::sync::Arc<Segment>)>,
    covered: usize,
}

impl PassiveRuns {
    pub(super) fn extend(&mut self, text: &str) {
        if text.len() <= self.covered || text.len() > 4 * 1024 * 1024 {
            return;
        }
        let segment = Segment::new(&text[self.covered..]);
        self.segments
            .push((self.covered, std::sync::Arc::new(segment)));
        self.covered = text.len();
    }

    pub(super) fn end(&self, start: usize, limit: usize, cursor: &mut usize) -> Option<usize> {
        if start >= self.covered {
            return None;
        }
        while self
            .segments
            .get(*cursor + 1)
            .is_some_and(|next| next.0 <= start)
        {
            *cursor += 1;
        }
        if self.segments[*cursor].0 > start {
            *cursor = self.segments.partition_point(|entry| entry.0 <= start) - 1;
        }
        let (base, segment) = &self.segments[*cursor];
        let end = segment.target(start - base);
        if end == u32::MAX {
            return None;
        }
        let end = base + end as usize;
        (end > start && end <= limit).then_some(end)
    }
}

struct Segment {
    distances: Vec<u8>,
    long_runs: Vec<(u32, u32)>,
}

impl Segment {
    fn new(text: &str) -> Self {
        let bytes = text.as_bytes();
        let length = u32::try_from(bytes.len()).expect("bounded passive index");
        let mut runs = Self {
            distances: vec![0; bytes.len() + 1],
            long_runs: Vec::new(),
        };
        let mut next = length;
        let mut line_end = bytes.len();
        for (offset, byte) in (0..length).zip(bytes.iter().copied()).rev() {
            let start = offset as usize;
            if byte == b'\n' {
                line_end = start + 1;
            }
            next = match byte {
                b'^' if bytes.get(start + 1) == Some(&b'^') => u32::MAX,
                b'!' => u32::MAX,
                b'{' if bytes.get(next as usize) == Some(&b'}') => runs.target(next as usize + 1),
                b'\\' | b'}' | b'`' | b'{' => offset,
                b'%' => {
                    let comment = text[start + 1..line_end].trim_start();
                    if comment.starts_with('\\')
                        || comment.starts_with("tift:")
                        || crate::syntax::is_escaped(text, start)
                    {
                        offset
                    } else {
                        runs.target(line_end)
                    }
                }
                _ => next,
            };
            runs.distances[start] = if next == u32::MAX {
                BLOCKED
            } else if next - offset < u32::from(LONG) {
                u8::try_from(next - offset).expect("short passive run")
            } else {
                if runs.long_runs.last().is_none_or(|&(_, end)| end != next) {
                    runs.long_runs.push((offset, next));
                }
                LONG
            };
        }
        runs
    }

    fn target(&self, start: usize) -> u32 {
        match self.distances[start] {
            BLOCKED => u32::MAX,
            LONG => {
                let index = self
                    .long_runs
                    .partition_point(|&(at, _)| at as usize >= start);
                self.long_runs[index - 1].1
            }
            distance => u32::try_from(start).expect("bounded passive index") + u32::from(distance),
        }
    }
}
