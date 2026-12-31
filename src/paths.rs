use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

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
        for dir in [
            &paths.data,
            &paths.logs,
            &paths.clipboard,
            &paths.tmp,
            &paths.tools,
            &paths.ddi,
        ] {
            fs::create_dir_all(dir).map_err(|e| {
                format!(
                    "Cannot create the data folder next to the executable:\n{}\n\n{e}\n\nMove the executable to a writable folder and start it again.",
                    dir.display()
                )
            })?;
        }
        paths.probe_writable()?;
        Ok(paths)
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

    /// Atomic write confined to the data directory tree.
    pub fn write_atomic(&self, target: &Path, bytes: &[u8]) -> std::io::Result<()> {
        if !target.starts_with(&self.data) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to write outside data/",
            ));
        }
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let file_name = target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("state");
        let tmp = self.tmp.join(format!("{file_name}.{stamp}.tmp"));
        {
            let mut f = OpenOptions::new().create_new(true).write(true).open(&tmp)?;
            f.write_all(bytes)?;
            f.sync_all()?;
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
}

