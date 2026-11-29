use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fs2::FileExt;

const LIMIT: u64 = 1 << 30;
const DAY: u64 = 86400;
const STATE: &str = ".tift-retention-v1";
const GATE: &str = ".tift-retention-lock";
const DIRTY: &str = ".tift-retention-dirty";

static ROOTS: LazyLock<Mutex<HashMap<PathBuf, u64>>> = LazyLock::new(Mutex::default);

#[derive(Clone, Copy)]
pub(super) enum Namespace {
    ResultV2,
    ProjectV1,
}

impl Namespace {
    fn directory(self) -> &'static str {
        match self {
            Self::ResultV2 => "v2",
            Self::ProjectV1 => "project-v1",
        }
    }

    fn is_payload(self, name: &str, hash: &str) -> bool {
        match self {
            Self::ResultV2 => name == format!("{hash}.json"),
            Self::ProjectV1 => name == hash,
        }
    }
}

pub(super) fn identity(value: &[u8]) -> blake3::Hash {
    blake3::hash(value)
}

pub(super) fn cache_path(directory: &Path, namespace: Namespace, key: &[u8]) -> PathBuf {
    let hash = identity(key).to_hex();
    let name = match namespace {
        Namespace::ResultV2 => format!("{hash}.json"),
        Namespace::ProjectV1 => hash.to_string(),
    };
    directory.join(namespace.directory()).join(name)
}

pub(super) fn resolve_directory(
    configured: Option<&Path>,
    default: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    configured.map(Path::to_owned).or_else(default)
}

pub(super) fn default_directory() -> Option<PathBuf> {
    let variable = |name| {
        std::env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    if let Some(directory) = std::env::var_os("TIFT_CACHE_HOME") {
        return (!directory.is_empty()).then(|| PathBuf::from(directory));
    }
    #[cfg(windows)]
    {
        variable("LOCALAPPDATA")
            .or_else(|| variable("USERPROFILE").map(|profile| profile.join("AppData/Local")))
            .map(|directory| directory.join("tift/cache"))
    }
    #[cfg(target_os = "macos")]
    {
        variable("HOME").map(|directory| directory.join("Library/Caches/tift"))
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        variable("XDG_CACHE_HOME")
            .or_else(|| variable("HOME").map(|directory| directory.join(".cache")))
            .map(|directory| directory.join("tift"))
    }
}

pub(super) enum LockMode {
    Shared,
    TryShared,
    Exclusive,
    TryExclusive,
}

pub(super) fn lock(path: &Path, mode: LockMode) -> io::Result<File> {
    let file = control(path)?;
    match mode {
        LockMode::Shared => FileExt::lock_shared(&file)?,
        LockMode::TryShared => FileExt::try_lock_shared(&file)?,
        LockMode::Exclusive => FileExt::lock_exclusive(&file)?,
        LockMode::TryExclusive => FileExt::try_lock_exclusive(&file)?,
    }
    Ok(file)
}

pub(super) fn lock_path(entry: &Path) -> PathBuf {
    entry.with_extension("lock")
}

pub(super) fn publish(temp: tempfile::TempPath, path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if !plain(&metadata) || !metadata.is_file() => {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    publish_file(temp, path)
}

#[cfg(not(windows))]
fn publish_file(temp: tempfile::TempPath, path: &Path) -> io::Result<()> {
    temp.persist(path)
        .map(|_| ())
        .map_err(|failure| failure.error)
}

#[cfg(windows)]
fn publish_file(mut temp: tempfile::TempPath, path: &Path) -> io::Result<()> {
    let mut delays = [1, 1, 2, 4, 8, 16].into_iter();
    loop {
        match temp.persist(path) {
            Ok(()) => return Ok(()),
            Err(failure) => {
                let Some(delay) = delays
                    .next()
                    .filter(|_| replace_contention(&failure.error, path))
                else {
                    return Err(failure.error);
                };
                temp = failure.path;
                std::thread::sleep(std::time::Duration::from_millis(delay));
            }
        }
    }
}

#[cfg(windows)]
pub(super) fn replace_contention(error: &io::Error, path: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;

    const DELETE_ACCESS: u32 = 0x0001_0000;
    match error.raw_os_error() {
        Some(32 | 33) => true,
        Some(5)
            if fs::symlink_metadata(path).is_ok_and(|meta| {
                plain(&meta) && meta.is_file() && !meta.permissions().readonly()
            }) =>
        {
            match fs::OpenOptions::new().access_mode(DELETE_ACCESS).open(path) {
                Ok(_) => true,
                Err(probe) => matches!(probe.raw_os_error(), Some(32 | 33)),
            }
        }
        _ => false,
    }
}

fn plain(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return false;
        }
    }
    !metadata.is_symlink()
}

fn directory(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if plain(&meta) && meta.is_dir() {
        Ok(())
    } else {
        Err(io::ErrorKind::InvalidInput.into())
    }
}

fn control(path: &Path) -> io::Result<File> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !plain(&meta) || !meta.is_file() => {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

pub(super) struct Lease {
    _pin: File,
    root: PathBuf,
}

impl Lease {
    pub(super) fn acquire(path: &Path) -> Option<Self> {
        let namespace = path.parent()?;
        let root = namespace.parent()?;
        fs::create_dir_all(root).ok()?;
        directory(root).ok()?;
        let _gate = lock(&root.join(GATE), LockMode::Shared).ok()?;
        fs::create_dir_all(namespace).ok()?;
        directory(namespace).ok()?;
        let pin = lock(&path.with_extension("use"), LockMode::TryShared).ok()?;
        pin.set_modified(SystemTime::now()).ok()?;
        let root = root.to_owned();
        ROOTS.lock().ok()?.entry(root.clone()).or_default();
        Some(Self { _pin: pin, root })
    }

    pub(super) fn published(&self, old: u64, new: u64) {
        if new > old
            && let Ok(mut roots) = ROOTS.lock()
        {
            let growth = roots.entry(self.root.clone()).or_default();
            *growth = growth.saturating_add(new - old);
        }
    }
}

#[derive(Default)]
pub(super) struct Report {
    pub(super) bytes: u64,
    pub(super) active: usize,
}

struct Candidate {
    used: SystemTime,
    bytes: u64,
    files: Vec<PathBuf>,
}

fn inventory(root: &Path) -> io::Result<HashMap<PathBuf, Candidate>> {
    let mut records = HashMap::new();
    for namespace in [Namespace::ResultV2, Namespace::ProjectV1] {
        let parent = root.join(namespace.directory());
        match directory(&parent) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            result => result?,
        }
        for item in fs::read_dir(&parent)? {
            let item = item?;
            let name = item.file_name();
            let Some(name) = name.to_str() else { continue };
            let (hash, ext) = name.split_once('.').unwrap_or((name, ""));
            if hash.len() != 64
                || !hash
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            {
                continue;
            }
            let payload = namespace.is_payload(name, hash);
            if !payload && ext != "use" && ext != "lock" {
                continue;
            }
            let path = item.path();
            let meta = match fs::symlink_metadata(&path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                result => result?,
            };
            if !plain(&meta) || !meta.is_file() || (!payload && meta.len() != 0) {
                continue;
            }
            let entry = records
                .entry(parent.join(hash))
                .or_insert_with(|| Candidate {
                    used: UNIX_EPOCH,
                    bytes: 0,
                    files: Vec::new(),
                });
            if payload || ext == "use" {
                entry.used = entry.used.max(meta.modified()?);
            }
            entry.bytes += meta.len();
            entry.files.push(path);
        }
    }
    Ok(records)
}

fn remove(
    gate: &File,
    key: &Path,
    candidate: Candidate,
    report: &mut Report,
    clear: bool,
) -> io::Result<()> {
    FileExt::lock_exclusive(gate)?;
    let result = remove_locked(key, candidate, report, clear);
    FileExt::unlock(gate)?;
    result
}

fn remove_locked(
    key: &Path,
    candidate: Candidate,
    report: &mut Report,
    clear: bool,
) -> io::Result<()> {
    let mut guards = Vec::new();
    for ext in ["use", "lock"] {
        let path = key.with_extension(ext);
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Ok(meta) if !plain(&meta) || !meta.is_file() || meta.len() != 0 => return Ok(()),
            Ok(meta) if !clear && ext == "use" && meta.modified()? > candidate.used => {
                return Ok(());
            }
            result => {
                result?;
            }
        }
        match lock(&path, LockMode::TryExclusive) {
            Ok(file) => guards.push(file),
            Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
                report.active += 1;
                return Ok(());
            }
            Err(error) => return Err(error),
        }
    }
    for path in candidate.files {
        let meta = fs::symlink_metadata(&path)?;
        if !plain(&meta) || !meta.is_file() {
            continue;
        }
        fs::remove_file(&path)
            .map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", key.display())))?;
        report.bytes += meta.len();
    }
    Ok(())
}

fn sweep(root: &Path, clear: bool, now: SystemTime, limit: u64) -> io::Result<(Report, u64)> {
    let gate = control(&root.join(GATE))?;
    let records = inventory(root)?;
    let total: u64 = records.values().map(|entry| entry.bytes).sum();
    let mut report = Report::default();
    let mut recent = Vec::new();
    for (key, entry) in records {
        if clear
            || now.duration_since(entry.used).unwrap_or_default() >= Duration::from_secs(30 * DAY)
        {
            remove(&gate, &key, entry, &mut report, clear)?;
        } else if total >= limit {
            recent.push((key, entry));
        }
    }
    if !clear && total.saturating_sub(report.bytes) >= limit {
        recent
            .sort_unstable_by(|left, right| (left.1.used, &left.0).cmp(&(right.1.used, &right.0)));
        for (key, entry) in recent {
            if total.saturating_sub(report.bytes) <= limit * 4 / 5 {
                break;
            }
            remove(&gate, &key, entry, &mut report, clear)?;
        }
    }
    let remaining = total.saturating_sub(report.bytes);
    Ok((report, remaining))
}

enum Action {
    Schedule(u64),
    Sweep,
    Clear,
}

fn launch(root: &Path) -> io::Result<()> {
    let mut command = Command::new(std::env::current_exe()?);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    command
        .arg("--maintain-cache")
        .arg(root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

fn service(root: &Path, action: Action) -> io::Result<Report> {
    directory(root)?;
    let gate_path = root.join(STATE);
    let (mut gate, growth) = match action {
        Action::Schedule(growth) => match lock(&gate_path, LockMode::TryExclusive) {
            Ok(gate) => (gate, growth),
            Err(_) => {
                if growth > 0 {
                    let _ = File::create_new(root.join(DIRTY));
                }
                return Ok(Report::default());
            }
        },
        _ => (lock(&gate_path, LockMode::Exclusive)?, 0),
    };
    let now = SystemTime::now();
    let seconds = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let mut state = [0; 16];
    let valid = gate.read_exact(&mut state).is_ok();
    let mut next = u64::from_le_bytes(state[..8].try_into().unwrap());
    let mut budget = u64::from_le_bytes(state[8..].try_into().unwrap());
    let dirty = root.join(DIRTY);
    let invalidated = fs::symlink_metadata(&dirty)
        .is_ok_and(|meta| plain(&meta) && meta.is_file() && meta.len() == 0);
    let mut report = Report::default();
    if !matches!(action, Action::Schedule(_))
        || !valid
        || invalidated
        || seconds >= next
        || next > seconds.saturating_add(DAY)
        || growth >= budget
    {
        if invalidated {
            fs::remove_file(&dirty)?;
        }
        if matches!(action, Action::Schedule(_)) {
            launch(root)?;
            (next, budget) = (seconds + 60, LIMIT);
        } else {
            let remaining;
            (report, remaining) = sweep(root, matches!(action, Action::Clear), now, LIMIT)?;
            (next, budget) = if remaining >= LIMIT {
                (seconds + 60, LIMIT / 64)
            } else {
                (seconds + DAY, LIMIT - remaining)
            };
        }
    } else if growth != 0 {
        budget -= growth;
    } else {
        return Ok(report);
    }
    state[..8].copy_from_slice(&next.to_le_bytes());
    state[8..].copy_from_slice(&budget.to_le_bytes());
    gate.rewind()?;
    gate.write_all(&state)?;
    Ok(report)
}

pub(super) fn maintain() {
    if let Ok(mut roots) = ROOTS.lock() {
        let touched = std::mem::take(&mut *roots);
        drop(roots);
        for (root, growth) in touched {
            let _ = service(&root, Action::Schedule(growth));
        }
    }
}

pub(super) fn clear(root: &Path) -> io::Result<Report> {
    match fs::symlink_metadata(root) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Report::default()),
        _ => service(root, Action::Clear),
    }
}

pub(super) fn scheduled(root: &Path) -> io::Result<()> {
    service(root, Action::Sweep).map(|_| ())
}
