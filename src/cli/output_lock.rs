use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const LOCK_TIMEOUT: Duration = Duration::from_secs(30);

#[cfg(not(unix))]
pub(super) type OutputLock = File;

#[cfg(unix)]
pub(super) struct OutputLock {
    file: File,
    created: Option<PathBuf>,
}

fn lock_path(path: &Path) -> io::Result<PathBuf> {
    let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    #[cfg(windows)]
    let lower_name = name.to_string_lossy().to_lowercase();
    #[cfg(windows)]
    let name = std::ffi::OsStr::new(&lower_name);
    let id = blake3::hash(name.as_encoded_bytes()).to_hex();
    Ok(fs::canonicalize(parent)?.join(format!(".tift-lock-{id}")))
}

#[cfg(unix)]
fn still_named(file: &File, path: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;

    let current = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let held = file.metadata()?;
    Ok(current.is_file() && held.dev() == current.dev() && held.ino() == current.ino())
}

#[cfg(unix)]
impl Drop for OutputLock {
    fn drop(&mut self) {
        if let Some(path) = &self.created
            && still_named(&self.file, path).unwrap_or(false)
        {
            let _ = fs::remove_file(path);
        }
    }
}

fn open_existing(path: &Path, options: &fs::OpenOptions) -> io::Result<File> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::other("output lock must be a regular file"));
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("output lock must be a regular file"));
    }
    Ok(file)
}

fn wait_for_lock(file: &File, deadline: Instant) -> io::Result<()> {
    let mut delay = Duration::from_millis(1);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(fs::TryLockError::Error(error)) => return Err(error),
            Err(fs::TryLockError::WouldBlock) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                std::thread::sleep(delay.min(remaining));
                delay = (delay * 2).min(Duration::from_millis(50));
            }
        }
    }
}

fn acquire(path: &Path, deadline: Instant) -> io::Result<Option<OutputLock>> {
    let mut options = File::options();
    options.read(true).write(true);
    let mut create = options.clone();
    create.create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        create.custom_flags(FILE_FLAG_DELETE_ON_CLOSE);
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let (file, created) = match create.open(path) {
        Ok(file) => (file, true),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            match open_existing(path, &options) {
                Ok(file) => (file, false),
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error),
            }
        }
        Err(error) => return Err(error),
    };
    wait_for_lock(&file, deadline)?;
    #[cfg(unix)]
    {
        if !still_named(&file, path)? {
            return Ok(None);
        }
        Ok(Some(OutputLock {
            file,
            created: created.then(|| path.to_owned()),
        }))
    }
    #[cfg(not(unix))]
    {
        let _ = created;
        Ok(Some(file))
    }
}

pub(super) fn retry_windows_sharing() -> impl FnMut(&io::Error) -> bool {
    let mut delays = [1, 2, 4, 8, 16, 32, 64, 128, 256, 512].into_iter();
    move |error| {
        if cfg!(windows)
            && matches!(error.raw_os_error(), Some(5 | 32 | 33 | 303))
            && let Some(delay) = delays.next()
        {
            std::thread::sleep(Duration::from_millis(delay));
            return true;
        }
        false
    }
}

pub(super) fn lock_output(output: &Path) -> Result<OutputLock, String> {
    let path = lock_path(output).map_err(|error| format!("{}: {error}", output.display()))?;
    let deadline = Instant::now() + LOCK_TIMEOUT;
    let mut retry = retry_windows_sharing();
    loop {
        let error = match acquire(&path, deadline) {
            Ok(Some(guard)) => return Ok(guard),
            Ok(None) if Instant::now() < deadline => continue,
            Ok(None) => io::Error::from(io::ErrorKind::TimedOut),
            Err(error) => error,
        };
        if Instant::now() < deadline && retry(&error) {
            continue;
        }
        return Err(format!(
            "{}: cannot lock output ({}): {error}",
            output.display(),
            path.display()
        ));
    }
}
