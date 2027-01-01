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
        sink.detach_locked();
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    #[test]
    fn detach_does_not_deadlock_and_writes_reopen() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("ifluent-logs-detach-{stamp}"));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("ifluent-remote.log");
        let shared = SharedFile::open(&file).unwrap();
        // Other tests in this binary never initialise the global sink, so the
        // first set succeeds; tolerate a parallel initialiser if one appears.
        let _ = LOG_SINK.set(shared);

        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            detach();
            let _ = tx.send(());
        });
        rx.recv_timeout(Duration::from_secs(3))
            .expect("logging::detach deadlocked on the data disk lock");
        handle.join().unwrap();

        // The handle was dropped, and the next write lazily reopens the file.
        let mut sink = LOG_SINK.get().unwrap().clone();
        sink.write_all(b"after-detach\n").unwrap();
        sink.flush().unwrap();
        let raw = fs::read_to_string(&file).unwrap();
        assert!(raw.contains("after-detach"));

        // Wipe path already holds the disk lock; detach_for_wipe must not
        // re-acquire it.
        {
            let _disk = lock_data_disk();
            detach_for_wipe();
        }
        let _ = fs::remove_dir_all(dir);
    }
}
