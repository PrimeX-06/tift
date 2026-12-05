use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::Serialize;
use serde::de::DeserializeOwned;
use tift::Config;

const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_SLOTS: usize = 1024;
const MAGIC: &[u8; 8] = b"TIFTPRJ2";
const HEADER_BYTES: usize = MAGIC.len() + blake3::OUT_LEN;
const MAX_PAYLOAD: usize = MAX_BYTES - HEADER_BYTES;
const SLOT_HEADER_BYTES: usize = 2 * size_of::<u32>();

enum Slot {
    OnDisk(Range<usize>),
    Pending(Vec<u8>),
}

impl Slot {
    fn bytes<'a>(&'a self, file: &'a [u8]) -> &'a [u8] {
        match self {
            Self::OnDisk(range) => &file[range.clone()],
            Self::Pending(value) => value,
        }
    }
}

#[derive(Default)]
struct Slots {
    file: Vec<u8>,
    entries: BTreeMap<String, Slot>,
    size: usize,
}

pub struct ProjectCache {
    path: PathBuf,
    lease: OnceLock<super::cache_retention::Lease>,
    base: blake3::Hasher,
    slots: Slots,
    dirty: bool,
}

impl ProjectCache {
    pub(super) const fn has_saved_entries(&self) -> bool {
        !self.slots.file.is_empty()
    }

    pub(super) fn open(root: &Path, config: &Config) -> Option<Self> {
        Self::open_for_engine(root, config, super::persistent_cache::engine_hash()?)
    }

    fn open_for_engine(root: &Path, config: &Config, engine: blake3::Hash) -> Option<Self> {
        let path = Self::path(root, config)?;
        let mut base = blake3::Hasher::new();
        base.update(engine.as_bytes());
        if config.project.mains.is_some() {
            let mut options = config.clone();
            options.project.mains = None;
            serde_json::to_writer(&mut base, &options).ok()?;
        } else {
            serde_json::to_writer(&mut base, config).ok()?;
        }
        let lease = OnceLock::new();
        let slots = if path.is_file() {
            lease
                .set(super::cache_retention::Lease::acquire(&path)?)
                .ok()?;
            Self::read(&path).unwrap_or_default()
        } else {
            Slots::default()
        };
        Some(Self {
            path,
            lease,
            base,
            slots,
            dirty: false,
        })
    }

    pub(super) fn absent(root: &Path, config: &Config) -> bool {
        Self::path(root, config).is_some_and(|path| {
            fs::symlink_metadata(path).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        })
    }

    fn path(root: &Path, config: &Config) -> Option<PathBuf> {
        let directory = super::cache_retention::resolve_directory(
            config.cache.directory.as_deref(),
            super::cache_retention::default_directory,
        )?;
        Some(super::cache_retention::cache_path(
            &directory,
            super::cache_retention::Namespace::ProjectV1,
            root.as_os_str().as_encoded_bytes(),
        ))
    }

    fn read(path: &Path) -> Option<Slots> {
        use std::io::Read;

        // Windows can defer replacement while a reader has the previous file open.
        #[cfg(windows)]
        let _lock = super::cache_retention::lock(
            &super::cache_retention::lock_path(path),
            super::cache_retention::LockMode::Shared,
        )
        .ok()?;
        let metadata = fs::symlink_metadata(path).ok()?;
        if !metadata.is_file() || metadata.len() > MAX_BYTES as u64 {
            return None;
        }
        let mut file = Vec::with_capacity(usize::try_from(metadata.len()).ok()?);
        fs::File::open(path)
            .ok()?
            .take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut file)
            .ok()?;
        if file.len() > MAX_BYTES {
            return None;
        }
        let (checksum, payload) = file
            .strip_prefix(MAGIC)?
            .split_first_chunk::<{ blake3::OUT_LEN }>()?;
        if blake3::hash(payload).as_bytes() != checksum {
            return None;
        }
        let size = payload.len();
        let mut rest = payload;
        let mut entries = BTreeMap::new();
        while !rest.is_empty() {
            let key_len = read_length(&mut rest)?;
            let value_len = read_length(&mut rest)?;
            if entries.len() == MAX_SLOTS || value_len == 0 {
                return None;
            }
            let key = std::str::from_utf8(rest.split_off(..key_len)?).ok()?;
            let start = file.len() - rest.len();
            rest.split_off(..value_len)?;
            let slot = Slot::OnDisk(start..start + value_len);
            if entries.insert(key.to_owned(), slot).is_some() {
                return None;
            }
        }
        Some(Slots {
            file,
            entries,
            size,
        })
    }

    pub(super) fn key(&self, kind: u8, hashes: &[blake3::Hash]) -> String {
        let mut key = self.base.clone();
        key.update(&[kind]);
        for hash in hashes {
            key.update(hash.as_bytes());
        }
        key.finalize().to_hex().to_string()
    }

    pub(super) fn get<T: DeserializeOwned>(&self, key: &str) -> Option<T> {
        serde_json::from_slice(self.slots.entries.get(key)?.bytes(&self.slots.file)).ok()
    }

    pub(super) fn put(&mut self, key: String, value: &impl Serialize) {
        self.replace(key, value);
    }

    pub(super) fn contains(&self, key: &str) -> bool {
        self.slots.entries.contains_key(key)
    }

    pub(super) fn replace(&mut self, key: String, value: &impl Serialize) -> bool {
        let Some(limit) = (MAX_PAYLOAD - SLOT_HEADER_BYTES).checked_sub(key.len()) else {
            return false;
        };
        let mut writer = SlotWriter {
            data: Vec::new(),
            limit,
        };
        if serde_json::to_writer(&mut writer, value).is_err() {
            return false;
        }
        let slots = &mut self.slots;
        let overhead = SLOT_HEADER_BYTES + key.len();
        let entry_size = overhead + writer.data.len();
        if let Some(previous) = slots.entries.get(&key) {
            slots.size -= overhead + previous.bytes(&slots.file).len();
        } else if slots.entries.len() == MAX_SLOTS {
            *slots = Slots::default();
        }
        if slots.size + entry_size > MAX_PAYLOAD {
            *slots = Slots::default();
        }
        slots.entries.insert(key, Slot::Pending(writer.data));
        slots.size += entry_size;
        self.dirty = true;
        true
    }

    pub(super) fn flush(&self) -> Option<()> {
        self.write_snapshot().ok()
    }

    fn write_snapshot(&self) -> io::Result<()> {
        if !self.dirty {
            return Ok(());
        }
        let parent = self.path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let mut payload = Vec::with_capacity(self.slots.size);
        for (key, slot) in &self.slots.entries {
            let value = slot.bytes(&self.slots.file);
            for length in [key.len(), value.len()] {
                let length = u32::try_from(length).map_err(|_| io::ErrorKind::FileTooLarge)?;
                payload.extend_from_slice(&length.to_le_bytes());
            }
            payload.extend_from_slice(key.as_bytes());
            payload.extend_from_slice(value);
        }
        debug_assert_eq!(payload.len(), self.slots.size);
        let lease = if let Some(lease) = self.lease.get() {
            lease
        } else {
            let acquired = super::cache_retention::Lease::acquire(&self.path)
                .ok_or(io::ErrorKind::PermissionDenied)?;
            self.lease.get_or_init(|| acquired)
        };
        let _lock = super::cache_retention::lock(
            &super::cache_retention::lock_path(&self.path),
            super::cache_retention::LockMode::Exclusive,
        )?;
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        temp.write_all(MAGIC)?;
        temp.write_all(blake3::hash(&payload).as_bytes())?;
        temp.write_all(&payload)?;
        let old = fs::metadata(&self.path).map_or(0, |meta| meta.len());
        super::cache_retention::publish(temp.into_temp_path(), &self.path)?;
        lease.published(old, fs::metadata(&self.path)?.len());
        Ok(())
    }
}

fn read_length(bytes: &mut &[u8]) -> Option<usize> {
    Some(u32::from_le_bytes(*bytes.split_off(..4)?.first_chunk()?) as usize)
}

struct SlotWriter {
    data: Vec<u8>,
    limit: usize,
}

impl Write for SlotWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit - self.data.len() {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        self.data.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
