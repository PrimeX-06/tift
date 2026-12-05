//! Best-effort CLI result storage. Project configuration is prepared afresh
//! before lookup; in-process analysis reuse is independent of this storage.
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde::{Deserialize, Serialize, Serializer};
use serde_json::value::RawValue;
use tift::{CompiledConfig, Diagnostic, FileKind, FormatOutput, Severity};

pub use super::cache_retention::default_directory;

const SCHEMA: u32 = 2;
const MAX_ENTRY_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Default)]
pub struct PersistentCache {
    configs: Mutex<HashMap<usize, Arc<Options>>>,
    groups: HashMap<(blake3::Hash, blake3::Hash), Arc<Group>>,
    default_directory: OnceLock<Option<PathBuf>>,
}

struct Options {
    _config: Arc<CompiledConfig>,
    fingerprint: OnceLock<Option<blake3::Hash>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Bypassed,
    Hit,
    Miss,
}

pub struct Request {
    slot: Slot,
    key: String,
}

pub struct Slot {
    group: Arc<Group>,
    name: String,
    kind: u8,
}

impl Slot {
    pub fn may_hit(&self) -> bool {
        self.group.entries().contains_key(&self.name)
    }
}

struct Group {
    path: PathBuf,
    lease: OnceLock<Option<super::cache_retention::Lease>>,
    entries: OnceLock<BTreeMap<String, Box<RawValue>>>,
    pending: Mutex<BTreeMap<String, Box<RawValue>>>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GroupFile<Entries> {
    schema: u32,
    entries: Entries,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry<Text, Diagnostics> {
    schema: u32,
    key: Text,
    text: Text,
    diagnostics: Diagnostics,
    checksum: Text,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredDiagnostic<Message> {
    severity: u8,
    message: Message,
    start: usize,
    end: usize,
}

impl<Message: AsRef<str>> StoredDiagnostic<Message> {
    fn borrowed(&self) -> StoredDiagnostic<&str> {
        StoredDiagnostic {
            severity: self.severity,
            message: self.message.as_ref(),
            start: self.start,
            end: self.end,
        }
    }
}

struct Warnings<'a>(&'a [Diagnostic]);

impl<'a> Warnings<'a> {
    fn iter(&self) -> impl ExactSizeIterator<Item = StoredDiagnostic<&'a str>> {
        self.0.iter().map(|diagnostic| StoredDiagnostic {
            severity: 0,
            message: diagnostic.message.as_str(),
            start: diagnostic.span.start,
            end: diagnostic.span.end,
        })
    }
}

impl Serialize for Warnings<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.iter())
    }
}

impl PersistentCache {
    pub fn slot(&mut self, path: &Path, kind: FileKind, config: &CompiledConfig) -> Option<Slot> {
        if !config.config.cache.enabled {
            return None;
        }
        let directory = super::cache_retention::resolve_directory(
            config.config.cache.directory.as_deref(),
            || {
                self.default_directory
                    .get_or_init(super::cache_retention::default_directory)
                    .clone()
            },
        )?;
        let kind = match kind {
            FileKind::Tex => 0,
            FileKind::Style => 1,
            FileKind::Class => 2,
            FileKind::Bibtex => 3,
            FileKind::Dtx => 4,
            FileKind::Ins => 5,
            FileKind::Tikz => 6,
            FileKind::Bst => 7,
            FileKind::Ist => 8,
        };
        let mut slot = blake3::Hasher::new();
        field(&mut slot, path.as_os_str().as_encoded_bytes());
        slot.update(&[kind]);
        let parent = path.parent().unwrap_or(path);
        let group_name = super::cache_retention::identity(parent.as_os_str().as_encoded_bytes());
        let directory_id =
            super::cache_retention::identity(directory.as_os_str().as_encoded_bytes());
        let group = self
            .groups
            .entry((directory_id, group_name))
            .or_insert_with(|| {
                Arc::new(Group {
                    path: super::cache_retention::cache_path(
                        &directory,
                        super::cache_retention::Namespace::ResultV2,
                        parent.as_os_str().as_encoded_bytes(),
                    ),
                    lease: OnceLock::new(),
                    entries: OnceLock::new(),
                    pending: Mutex::default(),
                })
            });
        Some(Slot {
            group: Arc::clone(group),
            name: slot.finalize().to_hex().to_string(),
            kind,
        })
    }

    fn config_fingerprint(&self, config: &Arc<CompiledConfig>) -> Option<blake3::Hash> {
        let identity = Arc::as_ptr(config) as usize;
        let options = Arc::clone(
            self.configs
                .lock()
                .ok()?
                .entry(identity)
                .or_insert_with(|| {
                    Arc::new(Options {
                        _config: Arc::clone(config),
                        fingerprint: OnceLock::new(),
                    })
                }),
        );
        *options.fingerprint.get_or_init(|| {
            let mut options = config.config.clone();
            options.cache = tift::config::CacheConfig::default();
            let mut fingerprint = blake3::Hasher::new();
            serde_json::to_writer(&mut fingerprint, &options).ok()?;
            // Imported bindings affect formatting while remaining absent from
            // serialized user configuration. Include them in result identity.
            if options.docinput_listing {
                fingerprint.update(b"docinput-listing");
            }
            fingerprint.update(b"project-environment-aliases");
            serde_json::to_writer(
                &mut fingerprint,
                &options.syntax.inferred_environment_aliases,
            )
            .ok()?;
            fingerprint.update(b"project-environment-alias-events");
            serde_json::to_writer(&mut fingerprint, &options.syntax.environment_alias_events)
                .ok()?;
            fingerprint.update(b"project-environment-arguments");
            serde_json::to_writer(
                &mut fingerprint,
                &options.syntax.inferred_environment_arguments,
            )
            .ok()?;
            fingerprint.update(b"project-environment-argument-events");
            serde_json::to_writer(
                &mut fingerprint,
                &(
                    &options.syntax.environment_argument_events,
                    &options.syntax.verbatim_environment_events,
                ),
            )
            .ok()?;
            fingerprint.update(b"project-package-load-events");
            serde_json::to_writer(&mut fingerprint, &options.syntax.package_load_events).ok()?;
            if let Some(end) = options.syntax.project_document_end {
                fingerprint.update(b"project-document-end");
                serde_json::to_writer(&mut fingerprint, &end).ok()?;
            }
            if !options.syntax.entry_short_verbs.is_empty() {
                fingerprint.update(b"entry-short-verb");
                serde_json::to_writer(&mut fingerprint, &options.syntax.entry_short_verbs).ok()?;
            }
            fingerprint.update(b"project-command-import-events");
            serde_json::to_writer(&mut fingerprint, &options.syntax.command_import_events).ok()?;
            serde_json::to_writer(&mut fingerprint, &options.syntax.column_import_events).ok()?;
            Some(fingerprint.finalize())
        })
    }

    pub fn request(
        &self,
        slot: Slot,
        source: &str,
        config: &Arc<CompiledConfig>,
        input_graph: Option<blake3::Hash>,
    ) -> Option<Request> {
        let engine = engine_hash()?;
        let mut hash = blake3::Hasher::new();
        hash.update(b"tift-result-cache-v3");
        hash.update(engine.as_bytes());
        hash.update(self.config_fingerprint(config)?.as_bytes());
        hash.update(&[slot.kind]);
        field(
            &mut hash,
            input_graph.as_ref().map_or(&[], |graph| graph.as_bytes()),
        );
        field(&mut hash, source.as_bytes());
        let key = hash.finalize().to_hex().to_string();
        Some(Request { slot, key })
    }

    pub fn flush(&self) {
        for group in self.groups.values() {
            group.flush();
        }
        super::cache_retention::maintain();
    }
}

impl Request {
    pub fn selection(&self, ranges: &tift::LineRanges) -> Self {
        let mut hash = blake3::Hasher::new();
        field(&mut hash, self.key.as_bytes());
        field(&mut hash, ranges.to_string().as_bytes());
        Self {
            slot: Slot {
                group: Arc::clone(&self.slot.group),
                name: format!("{}.selection", self.slot.name),
                kind: self.slot.kind,
            },
            key: hash.finalize().to_hex().to_string(),
        }
    }

    pub fn load(&self, source: &str) -> Option<FormatOutput> {
        let raw = self.slot.group.entries().get(&self.slot.name)?;
        let entry: Entry<String, Vec<StoredDiagnostic<String>>> =
            serde_json::from_str(raw.get()).ok()?;
        if entry.schema != SCHEMA
            || entry.key != self.key
            || entry.checksum
                != checksum(
                    &entry.text,
                    entry.diagnostics.iter().map(StoredDiagnostic::borrowed),
                )
                .to_hex()
                .as_str()
        {
            return None;
        }
        let mut diagnostics = Vec::with_capacity(entry.diagnostics.len());
        for diagnostic in entry.diagnostics {
            if diagnostic.severity != 0
                || diagnostic.start > diagnostic.end
                || diagnostic.end > source.len()
                || !source.is_char_boundary(diagnostic.start)
                || !source.is_char_boundary(diagnostic.end)
            {
                return None;
            }
            diagnostics.push(Diagnostic {
                severity: Severity::Warning,
                message: diagnostic.message,
                span: diagnostic.start..diagnostic.end,
            });
        }
        Some(FormatOutput {
            text: entry.text,
            diagnostics,
        })
    }

    pub fn store(&self, output: &FormatOutput) {
        if output.text.len() as u64 > MAX_ENTRY_BYTES
            || output
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.severity == Severity::Error)
        {
            return;
        }
        let warnings = Warnings(&output.diagnostics);
        let digest = checksum(&output.text, warnings.iter()).to_hex();
        let entry = Entry {
            schema: SCHEMA,
            key: self.key.as_str(),
            text: output.text.as_str(),
            diagnostics: warnings,
            checksum: digest.as_str(),
        };
        if let Ok(entry) = serde_json::value::to_raw_value(&entry)
            && let Ok(mut pending) = self.slot.group.pending.lock()
        {
            pending.insert(self.slot.name.clone(), entry);
        }
    }
}

impl Group {
    fn lease(&self) -> Option<&super::cache_retention::Lease> {
        self.lease
            .get_or_init(|| super::cache_retention::Lease::acquire(&self.path))
            .as_ref()
    }

    fn entries(&self) -> &BTreeMap<String, Box<RawValue>> {
        self.entries.get_or_init(|| {
            if self.path.is_file() && self.lease().is_some() {
                read_group(&self.path).unwrap_or_default()
            } else {
                BTreeMap::new()
            }
        })
    }

    fn flush(&self) {
        use std::io::{BufWriter, Write};

        let Ok(mut pending) = self.pending.lock() else {
            return;
        };
        if pending.is_empty() {
            return;
        }
        let Some(parent) = self.path.parent() else {
            return;
        };
        let Some(lease) = self.lease() else { return };
        if fs::symlink_metadata(&self.path).is_ok_and(|metadata| !metadata.is_file()) {
            return;
        }
        // An OS lock survives neither process exit nor a crash. Keeping its
        // inode in place ensures independent processes lock the same object.
        let lock_path = super::cache_retention::lock_path(&self.path);
        let Ok(_lock) = super::cache_retention::lock(
            &lock_path,
            super::cache_retention::LockMode::TryExclusive,
        ) else {
            return;
        };
        let current = read_group(&self.path).unwrap_or_default();
        let updates = std::mem::take(&mut *pending);
        let entries: BTreeMap<_, _> = self
            .entries
            .get()
            .into_iter()
            .flatten()
            .chain(&current)
            .chain(&updates)
            .map(|(slot, entry)| (slot.as_str(), entry.as_ref()))
            .collect();
        let file = GroupFile {
            schema: SCHEMA,
            entries,
        };
        let Ok(mut temporary) = tempfile::NamedTempFile::new_in(parent) else {
            return;
        };
        let written = {
            let mut writer = BufWriter::new(&mut temporary);
            serde_json::to_writer(&mut writer, &file).is_ok() && writer.flush().is_ok()
        };
        if !written
            || temporary
                .as_file()
                .metadata()
                .map_or(true, |metadata| metadata.len() > MAX_ENTRY_BYTES)
        {
            return;
        }
        let old = fs::metadata(&self.path).map_or(0, |metadata| metadata.len());
        if super::cache_retention::publish(temporary.into_temp_path(), &self.path).is_ok()
            && let Ok(meta) = fs::metadata(&self.path)
        {
            lease.published(old, meta.len());
        }
    }
}

fn read_group(path: &Path) -> Option<BTreeMap<String, Box<RawValue>>> {
    use std::io::Read;

    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_ENTRY_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(MAX_ENTRY_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_ENTRY_BYTES {
        return None;
    }
    let file: GroupFile<BTreeMap<String, Box<RawValue>>> = serde_json::from_slice(&bytes).ok()?;
    (file.schema == SCHEMA).then_some(file.entries)
}

fn checksum<'a>(
    text: &str,
    diagnostics: impl IntoIterator<Item = StoredDiagnostic<&'a str>>,
) -> blake3::Hash {
    let mut hash = blake3::Hasher::new();
    field(&mut hash, text.as_bytes());
    for diagnostic in diagnostics {
        hash.update(&[diagnostic.severity]);
        hash.update(&(diagnostic.start as u64).to_le_bytes());
        hash.update(&(diagnostic.end as u64).to_le_bytes());
        field(&mut hash, diagnostic.message.as_bytes());
    }
    hash.finalize()
}

fn field(hash: &mut blake3::Hasher, value: &[u8]) {
    hash.update(&(value.len() as u64).to_le_bytes());
    hash.update(value);
}

pub fn engine_hash() -> Option<blake3::Hash> {
    static ENGINE: OnceLock<Option<blake3::Hash>> = OnceLock::new();
    *ENGINE.get_or_init(|| {
        let mut reader = fs::File::open(std::env::current_exe().ok()?).ok()?;
        let mut hash = blake3::Hasher::new();
        std::io::copy(&mut reader, &mut hash).ok()?;
        Some(hash.finalize())
    })
}
