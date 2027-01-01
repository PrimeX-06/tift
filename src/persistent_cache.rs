//! Best-effort CLI result storage. Project configuration is prepared afresh
//! before lookup; in-process analysis reuse is independent of this storage.
use std::collections::HashMap;
use std::fs;
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use crate::{CompiledConfig, Diagnostic, FileKind, FormatOutput, Severity};
use serde::{Deserialize, Serialize, Serializer};

pub use super::cache_retention::default_directory;

const SCHEMA: u32 = 3;
const MAX_ENTRY_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Default)]
pub struct PersistentCache {
    configs: Mutex<HashMap<usize, Arc<Options>>>,
    default_directory: OnceLock<Option<PathBuf>>,
}

struct Options {
    _config: Weak<CompiledConfig>,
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

pub struct PendingRequest {
    slot: Slot,
    input: blake3::Hash,
}

impl PendingRequest {
    pub fn finish(self, input_graph: Option<blake3::Hash>) -> Request {
        let mut hash = blake3::Hasher::new();
        hash.update(self.input.as_bytes());
        field(
            &mut hash,
            input_graph.as_ref().map_or(&[], |graph| graph.as_bytes()),
        );
        Request {
            slot: self.slot,
            key: hash.finalize().to_hex().to_string(),
        }
    }
}

pub struct Slot {
    path: PathBuf,
    kind: u8,
}

impl Slot {
    pub fn may_hit(&self) -> bool {
        self.path.is_file()
    }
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
    pub fn slot(&self, path: &Path, kind: FileKind, config: &CompiledConfig) -> Option<Slot> {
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
        Some(Slot {
            path: super::cache_retention::cache_path(
                &directory,
                super::cache_retention::Namespace::ResultV3,
                slot.finalize().as_bytes(),
            ),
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
                        _config: Arc::downgrade(config),
                        fingerprint: OnceLock::new(),
                    })
                }),
        );
        *options.fingerprint.get_or_init(|| {
            let mut options = config.config.clone();
            options.cache = crate::config::CacheConfig::default();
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
            serde_json::to_writer(&mut fingerprint, &options.syntax.verb_reader_events).ok()?;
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
        Some(
            self.pending_request(slot, source, config)?
                .finish(input_graph),
        )
    }

    pub fn pending_request(
        &self,
        slot: Slot,
        source: &str,
        config: &Arc<CompiledConfig>,
    ) -> Option<PendingRequest> {
        let engine = engine_hash()?;
        let mut hash = blake3::Hasher::new();
        hash.update(b"tift-result-cache-v3");
        hash.update(engine.as_bytes());
        hash.update(self.config_fingerprint(config)?.as_bytes());
        hash.update(&[slot.kind]);
        field(&mut hash, source.as_bytes());
        Some(PendingRequest {
            slot,
            input: hash.finalize(),
        })
    }

    pub fn maintain() {
        super::cache_retention::maintain();
    }
}

impl Request {
    pub fn selection(&self, ranges: &crate::LineRanges) -> Self {
        let mut hash = blake3::Hasher::new();
        field(&mut hash, self.key.as_bytes());
        field(&mut hash, ranges.to_string().as_bytes());
        Self {
            slot: Slot {
                path: self.slot.path.with_file_name(format!(
                    "{}.json",
                    blake3::hash(self.slot.path.file_name().unwrap().as_encoded_bytes()).to_hex()
                )),
                kind: self.slot.kind,
            },
            key: hash.finalize().to_hex().to_string(),
        }
    }

    pub fn load(&self, source: &str) -> Option<FormatOutput> {
        let path = &self.slot.path;
        let meta = fs::symlink_metadata(path).ok()?;
        if !meta.is_file() || meta.len() > MAX_ENTRY_BYTES {
            return None;
        }
        let _lease = super::cache_retention::Lease::acquire(path)?;
        let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).ok()?.checked_add(1)?);
        fs::File::open(path)
            .ok()?
            .take(MAX_ENTRY_BYTES + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() as u64 > MAX_ENTRY_BYTES {
            return None;
        }
        let entry: Entry<String, Vec<StoredDiagnostic<String>>> =
            serde_json::from_slice(&bytes).ok()?;
        drop(bytes);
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
        self.publish(|writer| serde_json::to_writer(writer, &entry).map_err(io::Error::from));
    }

    /// Publish the same v3 record from a known-length UTF-8 snapshot. Source
    /// errors remain reportable; cache I/O is best effort, as in `store`.
    pub fn store_reader(
        &self,
        mut source: impl Read,
        len: u64,
        diagnostics: &[Diagnostic],
    ) -> io::Result<()> {
        if len > MAX_ENTRY_BYTES || diagnostics.iter().any(|d| d.severity == Severity::Error) {
            return Ok(());
        }
        let warnings = Warnings(diagnostics);
        let mut source_error = Ok(());
        self.publish(|writer| {
            write!(writer, "{{\"schema\":{SCHEMA},\"key\":")?;
            serde_json::to_writer(&mut *writer, &self.key)?;
            writer.write_all(b",\"text\":\"")?;
            let mut hash = blake3::Hasher::new();
            hash.update(&len.to_le_bytes());
            let mut remaining = len;
            let mut buffer = [0; 8192];
            let mut carry = 0;
            let mut quoted = Vec::new();
            while remaining > 0 {
                let n = usize::try_from(remaining.min((buffer.len() - carry) as u64))
                    .expect("chunk length");
                let chunk = &mut buffer[carry..carry + n];
                if let Err(error) = source.read_exact(chunk) {
                    source_error = Err(error);
                    return Err(io::Error::other("cache snapshot read failed"));
                }
                hash.update(chunk);
                remaining -= n as u64;
                let used = carry + n;
                let valid = match std::str::from_utf8(&buffer[..used]) {
                    Ok(text) => text,
                    Err(error) if error.error_len().is_none() && remaining != 0 => {
                        std::str::from_utf8(&buffer[..error.valid_up_to()])
                            .expect("validated prefix")
                    }
                    Err(error) => {
                        source_error = Err(io::Error::new(io::ErrorKind::InvalidData, error));
                        return Err(io::Error::other("invalid cache snapshot"));
                    }
                };
                let end = valid.len();
                quoted.clear();
                serde_json::to_writer(&mut quoted, valid)?;
                writer.write_all(&quoted[1..quoted.len() - 1])?;
                buffer.copy_within(end..used, 0);
                carry = used - end;
            }
            writer.write_all(b"\",\"diagnostics\":")?;
            serde_json::to_writer(&mut *writer, &warnings)?;
            let digest = finish_checksum(hash, warnings.iter());
            write!(writer, ",\"checksum\":\"{}\"}}", digest.to_hex())
        });
        source_error
    }

    fn publish(
        &self,
        emit: impl FnOnce(&mut BufWriter<&mut tempfile::NamedTempFile>) -> io::Result<()>,
    ) {
        let path = &self.slot.path;
        let Some(parent) = path.parent() else {
            return;
        };
        let Some(lease) = super::cache_retention::Lease::acquire(path) else {
            return;
        };
        let lock_path = super::cache_retention::lock_path(path);
        let Ok(_lock) = super::cache_retention::lock(
            &lock_path,
            super::cache_retention::LockMode::TryExclusive,
        ) else {
            return;
        };
        let Ok(mut temporary) = tempfile::NamedTempFile::new_in(parent) else {
            return;
        };
        let written = {
            let mut writer = BufWriter::new(&mut temporary);
            emit(&mut writer).is_ok() && writer.flush().is_ok()
        };
        if !written {
            return;
        }
        let Ok(metadata) = temporary.as_file().metadata() else {
            return;
        };
        let size = metadata.len();
        if size > MAX_ENTRY_BYTES {
            return;
        }
        let old = fs::metadata(path).map_or(0, |metadata| metadata.len());
        if super::cache_retention::publish(temporary.into_temp_path(), path).is_ok() {
            lease.published(old, size);
        }
    }
}

fn checksum<'a>(
    text: &str,
    diagnostics: impl IntoIterator<Item = StoredDiagnostic<&'a str>>,
) -> blake3::Hash {
    let mut hash = blake3::Hasher::new();
    field(&mut hash, text.as_bytes());
    finish_checksum(hash, diagnostics)
}

fn finish_checksum<'a>(
    mut hash: blake3::Hasher,
    diagnostics: impl IntoIterator<Item = StoredDiagnostic<&'a str>>,
) -> blake3::Hash {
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
