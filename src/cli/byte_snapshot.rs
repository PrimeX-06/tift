use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::Mutex;

#[derive(Default)]
pub(super) struct ResultSpool(Mutex<Option<File>>);

#[derive(Clone, Copy)]
pub(super) struct SpoolSpan {
    offset: u64,
    pub(super) len: u64,
}

impl ResultSpool {
    fn with_file<T>(&self, operation: impl FnOnce(&mut File) -> io::Result<T>) -> io::Result<T> {
        let mut guard = self
            .0
            .lock()
            .map_err(|_| io::Error::other("result spool poisoned"))?;
        if guard.is_none() {
            *guard = Some(tempfile::tempfile()?);
        }
        operation(guard.as_mut().expect("initialized result spool"))
    }

    pub(super) fn write(&self, bytes: &[u8]) -> io::Result<SpoolSpan> {
        self.with_file(|file| {
            let offset = file.seek(SeekFrom::End(0))?;
            file.write_all(bytes)?;
            Ok(SpoolSpan {
                offset,
                len: bytes.len() as u64,
            })
        })
    }

    pub(super) fn write_from(&self, source: &mut impl Read) -> io::Result<SpoolSpan> {
        self.with_file(|file| {
            let offset = file.seek(SeekFrom::End(0))?;
            let len = io::copy(source, file)?;
            Ok(SpoolSpan { offset, len })
        })
    }

    pub(super) const fn snapshot(&self, span: SpoolSpan) -> ByteSnapshot<'_> {
        ByteSnapshot::Spool(self, span)
    }
}

/// Copying the descriptor starts an independent cursor on immutable bytes.
#[derive(Clone, Copy)]
pub(super) enum ByteSnapshot<'a> {
    Memory(&'a [u8]),
    Spool(&'a ResultSpool, SpoolSpan),
}

impl ByteSnapshot<'_> {
    const fn len(self) -> u64 {
        match self {
            Self::Memory(bytes) => bytes.len() as u64,
            Self::Spool(_, span) => span.len,
        }
    }

    pub(super) fn copy_to(mut self, out: &mut impl Write) -> io::Result<()> {
        if let Self::Memory(bytes) = self {
            return out.write_all(bytes);
        }
        io::copy(&mut self, out).map(|_| ())
    }

    pub(super) fn equals(self, other: Self) -> io::Result<bool> {
        if self.len() != other.len() {
            return Ok(false);
        }
        if let (Self::Memory(left), Self::Memory(right)) = (self, other) {
            return Ok(left == right);
        }
        self.matches_reader(other)
    }

    /// Compare both candidates against the same observed byte stream under the output lock.
    pub(super) fn match_pair(
        mut self,
        mut formatted: Self,
        mut current: impl Read,
    ) -> io::Result<(bool, bool)> {
        let mut original_matches = true;
        let mut formatted_matches = true;
        let mut bytes = [0; 8192];
        let mut scratch = [0; 8192];
        while original_matches || formatted_matches {
            let n = match current.read(&mut bytes) {
                Ok(0) => break,
                Ok(n) => n,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            };
            if original_matches {
                original_matches = self.read(&mut scratch[..n])? == n && bytes[..n] == scratch[..n];
            }
            if formatted_matches {
                formatted_matches =
                    formatted.read(&mut scratch[..n])? == n && bytes[..n] == scratch[..n];
            }
        }
        Ok((
            original_matches && self.len() == 0,
            formatted_matches && formatted.len() == 0,
        ))
    }

    pub(super) fn matches_reader(mut self, mut other: impl Read) -> io::Result<bool> {
        let mut left = [0; 8192];
        let mut right = [0; 8192];
        while self.len() > 0 {
            let n = self.read(&mut left)?;
            match other.read_exact(&mut right[..n]) {
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
                result => result?,
            }
            if left[..n] != right[..n] {
                return Ok(false);
            }
        }
        // A matching prefix is insufficient if the file grew.
        match other.read_exact(&mut right[..1]) {
            Ok(()) => Ok(false),
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(true),
            Err(e) => Err(e),
        }
    }
}

impl Read for ByteSnapshot<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Memory(bytes) => bytes.read(buffer),
            Self::Spool(spool, span) => {
                let n = usize::try_from(span.len.min(buffer.len() as u64)).expect("buffer length");
                if n != 0 {
                    // Hold the shared cursor only for this read, never across calls into a sink.
                    spool.with_file(|file| {
                        file.seek(SeekFrom::Start(span.offset))?;
                        file.read_exact(&mut buffer[..n])
                    })?;
                    span.offset += n as u64;
                    span.len -= n as u64;
                }
                Ok(n)
            }
        }
    }
}
