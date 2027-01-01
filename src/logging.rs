use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use tracing_subscriber::fmt::writer::{MakeWriter, MakeWriterExt};

use crate::paths::lock_data_disk;

static LOG_SINK: OnceLock<SharedFile> = OnceLock::new();

/// File-only logger. No secrets are ever passed to tracing. The file handle is
/// dropped by [`detach`] during a re-pair wipe and reopened lazily on the next
/// log line, so Windows can delete `data/logs` with the rest of `data/`.
pub fn init(log_file: &Path) -> Result<(), String> {
    let shared = SharedFile::open(log_file)?;
    let _ = LOG_SINK.set(shared.clone());
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,idevice=warn"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_target(false)
        .with_writer(shared.with_max_level(tracing::Level::TRACE))
        .try_init()
        .map_err(|e| format!("logger already initialised: {e}"))
}

/// Closes the log file without shutting down the subscriber. Safe to call
/// before deleting `data/`; subsequent writes reopen the file lazily.
pub fn detach() {
    let _disk = lock_data_disk();
    if let Some(sink) = LOG_SINK.get() {
        sink.detach();
    }
}

/// Same as [`detach`] for callers that already hold `lock_data_disk()`
/// (`AppPaths::wipe_data`): closes the log handle before `data/logs` is
/// deleted without re-acquiring the non-reentrant disk lock.
pub(crate) fn detach_for_wipe() {
    if let Some(sink) = LOG_SINK.get() {
        sink.detach_locked();
    }
}

struct Sink {
    path: PathBuf,
    file: Option<File>,
}

#[derive(Clone)]
struct SharedFile(Arc<Mutex<Sink>>);

impl SharedFile {
    fn open(path: &Path) -> Result<Self, String> {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|e| format!("Cannot open {}: {e}", path.display()))?;
        Ok(Self(Arc::new(Mutex::new(Sink {
            path: path.to_path_buf(),
            file: Some(file),
        }))))
    }

    fn detach(&self) {
        let _disk = lock_data_disk();
        self.detach_locked();
    }

    fn detach_locked(&self) {
        if let Ok(mut sink) = self.0.lock() {
            sink.file.take();
        }
    }

    fn reopen(sink: &mut Sink) {
        if sink.file.is_some() {
            return;
        }
        if let Some(parent) = sink.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        sink.file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&sink.path)
            .ok();
    }
}

impl Write for SharedFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        // Serialize lazy reopen/write with a re-pair wipe: a background task
        // logging during the wipe must not reopen or lock `data/logs` while it
        // is being deleted. It reopens after the wipe into the fresh tree.
        let _disk = lock_data_disk();
        match self.0.lock() {
            Ok(mut sink) => {
                Self::reopen(&mut sink);
                match sink.file.as_mut() {
                    Some(file) => file.write(buf),
                    None => Ok(buf.len()),
                }
            }
            Err(_) => Ok(buf.len()),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        let _disk = lock_data_disk();
        match self.0.lock() {
            Ok(mut sink) => match sink.file.as_mut() {
                Some(file) => file.flush(),
                None => Ok(()),
            },
            Err(_) => Ok(()),
        }
    }
}

impl<'a> MakeWriter<'a> for SharedFile {
    type Writer = SharedFile;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}
