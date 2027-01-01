use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

static DATA_DISK_LOCK: Mutex<()> = Mutex::new(());
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Serializes destructive `data/` maintenance (re-pair wipe) against background
/// helpers that write into `data/` (DDI extraction), so a wipe cannot unlink a
/// cache tree while a helper is staging or renaming it — and a helper that was
/// already running when the wipe fired cannot recreate `data/ddi` afterwards.
pub(crate) fn lock_data_disk() -> MutexGuard<'static, ()> {
    DATA_DISK_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Every byte this app writes lives under `<exe dir>/data`.
/// No AppData, no registry, no %TEMP%, no Credential Manager.
#[derive(Debug, Clone)]
pub struct AppPaths {
    pub exe_dir: PathBuf,
    pub data: PathBuf,
    pub logs: PathBuf,
    pub clipboard: PathBuf,
    pub tmp: PathBuf,
    pub tools: PathBuf,
    pub ddi: PathBuf,
}

impl AppPaths {
    pub fn init() -> Result<Self, String> {
        let exe = std::env::current_exe()
            .map_err(|e| format!("Cannot locate the application executable: {e}"))?;
        let exe_dir = exe
            .parent()
            .ok_or_else(|| "Cannot determine the application folder.".to_string())?
            .to_path_buf();
        Self::from_exe_dir(exe_dir)
    }

    pub fn from_exe_dir(exe_dir: PathBuf) -> Result<Self, String> {
        let data = exe_dir.join("data");
        let paths = Self {
            exe_dir,
            logs: data.join("logs"),
            clipboard: data.join("clipboard"),
            tmp: data.join("tmp"),
            tools: data.join("tools"),
            ddi: data.join("ddi"),
            data,
        };
        paths.create_dirs()?;
        paths.probe_writable()?;
        Ok(paths)
    }

    /// Recreates the fixed directory tree under `data/`. Used at startup and
    /// after a re-pair wipe; safe to call when the directories already exist.
    pub fn create_dirs(&self) -> Result<(), String> {
        for dir in [
            &self.data,
            &self.logs,
            &self.clipboard,
            &self.tmp,
            &self.tools,
            &self.ddi,
        ] {
            fs::create_dir_all(dir).map_err(|e| {
                format!(
                    "Cannot create the data folder next to the executable:\n{}\n\n{e}\n\nMove the executable to a writable folder and start it again.",
                    dir.display()
                )
            })?;
        }
        Ok(())
    }

    /// Removes every file and folder under `data/` (settings, pairing secrets,
    /// key, clipboard scratch, logs, cached tools and DDI) and rebuilds the
    /// empty directory tree. The caller must close the open log handle first;
    /// on Windows an open file cannot be unlinked.
    pub fn wipe_data(&self) -> Result<(), String> {
        let _disk = lock_data_disk();
        // Close the log handle while holding the disk lock so no background
        // task can reopen it between detach and deletion.
        crate::logging::detach_for_wipe();
        let mut first_error: Option<String> = None;
        if self.data.is_dir() {
            let entries = fs::read_dir(&self.data)
                .map_err(|e| format!("Cannot list {}: {e}", self.data.display()))?;
            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(e) => {
                        first_error.get_or_insert(format!("Cannot read data entry: {e}"));
                        continue;
                    }
                };
                let path = entry.path();
                let result = if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    fs::remove_dir_all(&path)
                } else {
                    fs::remove_file(&path)
                };
                if let Err(e) = result {
                    first_error.get_or_insert(format!("Cannot remove {}: {e}", path.display()));
                }
            }
        }
        // Recreate the tree even after a partial failure so the app can keep
        // logging and persist a fresh settings/key pair instead of dying.
        self.create_dirs()?;
        if let Some(error) = first_error {
            return Err(error);
        }
        Ok(())
    }

    fn probe_writable(&self) -> Result<(), String> {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let probe = self.tmp.join(format!("write-test-{stamp}.tmp"));
        let result = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&probe)
            .and_then(|mut f| f.write_all(b"probe"));
        let _ = fs::remove_file(&probe);
        result.map_err(|e| {
            format!(
                "The application folder is not writable:\n{}\n\n{e}\n\nMove the executable to a writable folder and start it again.",
                self.tmp.display()
            )
        })
    }

    pub fn settings_file(&self) -> PathBuf {
        self.data.join("settings.json")
    }
    pub fn key_file(&self) -> PathBuf {
        self.data.join("key.bin")
    }
    pub fn secrets_file(&self) -> PathBuf {
        self.data.join("secrets.enc")
    }
    pub fn log_file(&self) -> PathBuf {
        self.logs.join("ifluent-remote.log")
    }

    /// Atomic write confined to the data directory tree. Takes the data disk
    /// lock so a settings/vault/key write cannot land in `data/` while a
    /// re-pair wipe is deleting or recreating the tree (and a wipe cannot
    /// unlink the temp file mid-write).
    pub fn write_atomic(&self, target: &Path, bytes: &[u8]) -> std::io::Result<()> {
        // Compare path components after canonicalizing the parent that must
        // already exist, so a sibling such as `<exe>/data-old/x` cannot pass a
        // lexical prefix check and a `..` segment cannot escape `data/`.
        let parent = target.parent().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "target has no parent")
        })?;
        let canonical_parent = fs::canonicalize(parent).or_else(|_| {
            // The target's parent may not exist yet; canonicalize the deepest
            // existing ancestor and verify the remaining relative path stays
            // inside the canonical data root.
            let data_root = fs::canonicalize(&self.data)?;
            let rel = parent.strip_prefix(&self.data).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "refusing to write outside data/",
                )
            })?;
            if rel
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "refusing to write outside data/",
                ));
            }
            let mut resolved = data_root;
            for comp in rel.components() {
                resolved.push(comp);
            }
            Ok::<PathBuf, std::io::Error>(resolved)
        })?;
        let data_root = fs::canonicalize(&self.data)?;
        if !canonical_parent.starts_with(&data_root) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to write outside data/",
            ));
        }
        let _disk = lock_data_disk();
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let file_name = target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("state");
        let tmp = self.tmp.join(format!("{file_name}.{stamp}.{seq}.tmp"));
        let write_result = (|| -> std::io::Result<()> {
            let mut f = OpenOptions::new().create_new(true).write(true).open(&tmp)?;
            f.write_all(bytes)?;
            f.sync_all()?;
            Ok(())
        })();
        if let Err(e) = write_result {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        match fs::rename(&tmp, target) {
            Ok(()) => Ok(()),
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("ifluent-paths-{tag}-{stamp}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn creates_tree_under_exe_dir() {
        let dir = scratch("tree");
        let paths = AppPaths::from_exe_dir(dir.clone()).unwrap();
        assert_eq!(paths.data, dir.join("data"));
        assert!(paths.logs.is_dir());
        assert!(paths.clipboard.is_dir());
        assert!(paths.tmp.is_dir());
        assert!(paths.tools.is_dir());
        assert!(paths.ddi.is_dir());
        assert!(fs::read_dir(&paths.tmp).unwrap().next().is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn wipe_data_removes_files_and_recreates_the_tree() {
        let dir = scratch("wipe");
        let paths = AppPaths::from_exe_dir(dir.clone()).unwrap();
        fs::write(paths.settings_file(), b"{}").unwrap();
        fs::write(paths.key_file(), b"key").unwrap();
        fs::write(paths.clipboard.join("tmp.bin"), b"clip").unwrap();
        fs::create_dir_all(paths.tools.join("nested")).unwrap();
        fs::write(paths.tools.join("nested").join("tool.exe"), b"x").unwrap();
        fs::write(dir.join("keep.txt"), b"outside").unwrap();
        paths.wipe_data().unwrap();
        assert!(!paths.settings_file().exists());
        assert!(!paths.key_file().exists());
        assert!(!paths.clipboard.join("tmp.bin").exists());
        assert!(!paths.tools.join("nested").exists());
        for d in [&paths.data, &paths.logs, &paths.clipboard, &paths.tmp, &paths.tools, &paths.ddi] {
            assert!(d.is_dir());
        }
        assert_eq!(fs::read(dir.join("keep.txt")).unwrap(), b"outside");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn write_atomic_rejects_outside_data() {
        let dir = scratch("outside");
        let paths = AppPaths::from_exe_dir(dir.clone()).unwrap();
        let outside = dir.join("settings.json");
        assert!(paths.write_atomic(&outside, b"x").is_err());
        let inside = paths.settings_file();
        paths.write_atomic(&inside, b"hello").unwrap();
        assert_eq!(fs::read(&inside).unwrap(), b"hello");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn write_atomic_rejects_parent_traversal_and_sibling_prefix() {
        let dir = scratch("containment");
        let paths = AppPaths::from_exe_dir(dir.clone()).unwrap();
        let traversal = paths.data.join("sub").join("..").join("..").join("escape.txt");
        assert!(paths.write_atomic(&traversal, b"x").is_err());
        let sibling = dir.join("data-old").join("escape.txt");
        assert!(paths.write_atomic(&sibling, b"x").is_err());
        assert!(!dir.join("escape.txt").exists());
        assert!(!dir.join("data-old").exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn write_atomic_cleans_temp_on_rename_failure() {
        let dir = scratch("rename-fail");
        let paths = AppPaths::from_exe_dir(dir.clone()).unwrap();
        // A directory at the target path makes rename fail.
        let target = paths.data.join("blocked");
        fs::create_dir_all(&target).unwrap();
        assert!(paths.write_atomic(&target, b"data").is_err());
        assert!(
            fs::read_dir(&paths.tmp).unwrap().next().is_none(),
            "failed rename must remove the temp file"
        );
        let _ = fs::remove_dir_all(dir);
    }
}

