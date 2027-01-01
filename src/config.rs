use std::fs;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::paths::AppPaths;

/// Default idle timeout before the mirrored stream stops. This never touches
/// the iPhone's own Auto-Lock; it only stops the PC-side stream.
pub const DEFAULT_IDLE_SECONDS: u64 = 60;

/// Selectable idle timeouts in seconds; 0 disables the automatic stop.
pub const IDLE_OPTIONS_SECONDS: &[u64] = &[0, 60, 120, 300, 600, 900, 1800, 3600];

pub fn valid_idle_seconds(seconds: u64) -> bool {
    seconds == 0 || seconds >= 60
}

/// Non-secret settings kept in `data/settings.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Stable host identity used for lockdown pairing and RPPairing.
    pub host_id: String,
    /// Device identity of the paired iPhone.
    pub udid: String,
    pub device_name: String,
    pub product_type: String,
    /// Tailscale peer chosen in the wizard.
    pub tailscale_host: String,
    pub tailscale_name: String,
    pub tailscale_ip: String,
    /// Last local Wi-Fi IP that answered for this paired iPhone; tried first
    /// on the next connection before mDNS multicast and the LAN scan.
    pub wifi_ip: String,
    pub idle_seconds: u64,
    pub wizard_done: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            host_id: String::new(),
            udid: String::new(),
            device_name: String::new(),
            product_type: String::new(),
            tailscale_host: String::new(),
            tailscale_name: String::new(),
            tailscale_ip: String::new(),
            wifi_ip: String::new(),
            idle_seconds: DEFAULT_IDLE_SECONDS,
            wizard_done: false,
        }
    }
}

pub struct ConfigStore {
    paths: AppPaths,
    inner: Mutex<Settings>,
}

impl ConfigStore {
    pub fn open(paths: AppPaths) -> Result<Arc<Self>, String> {
        let file = paths.settings_file();
        let mut settings = if file.exists() {
            let raw = fs::read(&file)
                .map_err(|e| format!("Cannot read {}: {e}", file.display()))?;
            match serde_json::from_slice::<Settings>(&raw) {
                Ok(settings) => settings,
                Err(e) => {
                    // A truncated or hand-edited settings.json must not brick
                    // startup. Preserve it for inspection and continue with
                    // fresh defaults so the wizard can re-establish pairing.
                    tracing::warn!(
                        "{} tidak valid ({e}); memakai pengaturan default",
                        file.display()
                    );
                    backup_file(&file);
                    Settings::default()
                }
            }
        } else {
            Settings::default()
        };
        if settings.host_id.is_empty() {
            settings.host_id = uuid::Uuid::new_v4().to_string().to_uppercase();
        }
        if !valid_idle_seconds(settings.idle_seconds) {
            settings.idle_seconds = DEFAULT_IDLE_SECONDS;
        }
        let store = Arc::new(Self {
            paths,
            inner: Mutex::new(settings),
        });
        {
            let guard = store.inner.lock().unwrap();
            store.persist_locked(&guard)?;
        }
        Ok(store)
    }

    pub fn paths(&self) -> &AppPaths {
        &self.paths
    }

    pub fn get(&self) -> Settings {
        self.inner.lock().unwrap().clone()
    }

    pub fn update<F: FnOnce(&mut Settings)>(&self, f: F) -> Result<Settings, String> {
        // Hold the settings lock across the disk write so two concurrent
        // updates (engine + background connect task) cannot persist out of
        // order and leave older state on disk. Mutate a copy and commit it
        // only after the atomic write succeeds, so a failed persist leaves
        // memory and disk consistent with each other.
        let mut guard = self.inner.lock().unwrap();
        let mut next = guard.clone();
        f(&mut next);
        self.persist_locked(&next)?;
        *guard = next;
        Ok(guard.clone())
    }

    /// Applies `f` only when `allowed` still holds under the settings lock.
    /// Background tasks (for example a Wi-Fi connect remembering its IP)
    /// carry identity from an older session; a `reset()` swaps `host_id`, so
    /// the stale writer is rejected instead of recreating fields in a wiped
    /// `data/` tree. Returns whether the update was applied. A failed persist
    /// leaves both the in-memory settings and the file unchanged.
    pub fn update_if<C, F>(&self, allowed: C, f: F) -> Result<bool, String>
    where
        C: FnOnce(&Settings) -> bool,
        F: FnOnce(&mut Settings),
    {
        let mut guard = self.inner.lock().unwrap();
        if !allowed(&guard) {
            return Ok(false);
        }
        let mut next = guard.clone();
        f(&mut next);
        self.persist_locked(&next)?;
        *guard = next;
        Ok(true)
    }

    /// Restores defaults with a brand-new host identity and writes them to
    /// `settings.json`. Used by re-pair after `data/` has been wiped. A failed
    /// persist keeps the previous host identity so pairing records written
    /// alongside it stay addressable.
    pub fn reset(&self) -> Result<Settings, String> {
        let mut guard = self.inner.lock().unwrap();
        let next = Settings {
            host_id: uuid::Uuid::new_v4().to_string().to_uppercase(),
            ..Settings::default()
        };
        self.persist_locked(&next)?;
        *guard = next;
        Ok(guard.clone())
    }

    fn persist_locked(&self, settings: &Settings) -> Result<(), String> {
        let mut raw = serde_json::to_vec_pretty(settings).map_err(|e| e.to_string())?;
        raw.push(b'\n');
        self.paths
            .write_atomic(&self.paths.settings_file(), &raw)
            .map_err(|e| format!("Cannot write settings: {e}"))
    }
}

/// Moves an invalid settings file aside as `<name>.corrupt`. Best effort: even
/// if the rename fails, the fresh settings write replaces the original path.
fn backup_file(path: &std::path::Path) {
    let mut backup = path.as_os_str().to_os_string();
    backup.push(".corrupt");
    let backup = std::path::PathBuf::from(backup);
    let _ = fs::remove_file(&backup);
    match fs::rename(path, &backup) {
        Ok(()) => tracing::warn!("salinan pengaturan rusak disimpan di {}", backup.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!("gagal memindahkan {}: {e}", path.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn scratch(tag: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("ifluent-config-{tag}-{stamp}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn first_open_generates_host_id_and_persists() {
        let dir = scratch("first");
        let paths = AppPaths::from_exe_dir(dir.clone()).unwrap();
        let store = ConfigStore::open(paths.clone()).unwrap();
        let first = store.get();
        assert_eq!(first.host_id.len(), 36);
        assert!(!first.wizard_done);
        drop(store);
        let again = ConfigStore::open(paths).unwrap();
        assert_eq!(again.get().host_id, first.host_id);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn update_survives_reopen() {
        let dir = scratch("update");
        let paths = AppPaths::from_exe_dir(dir.clone()).unwrap();
        let store = ConfigStore::open(paths.clone()).unwrap();
        store
            .update(|s| {
                s.udid = "00008110-0011223344556677".into();
                s.device_name = "iPhone".into();
                s.wizard_done = true;
            })
            .unwrap();
        drop(store);
        let again = ConfigStore::open(paths).unwrap();
        let s = again.get();
        assert_eq!(s.udid, "00008110-0011223344556677");
        assert!(s.wizard_done);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn reset_replaces_identity_and_clears_pairing_fields() {
        let dir = scratch("reset");
        let paths = AppPaths::from_exe_dir(dir.clone()).unwrap();
        let store = ConfigStore::open(paths.clone()).unwrap();
        let old_host = store.get().host_id;
        store
            .update(|s| {
                s.udid = "00008110-0011223344556677".into();
                s.device_name = "iPhone".into();
                s.wizard_done = true;
                s.tailscale_ip = "100.64.0.2".into();
                s.wifi_ip = "192.168.1.7".into();
                s.idle_seconds = 0;
            })
            .unwrap();
        let fresh = store.reset().unwrap();
        assert_eq!(fresh.host_id.len(), 36);
        assert_ne!(fresh.host_id, old_host);
        assert!(fresh.udid.is_empty());
        assert!(fresh.wifi_ip.is_empty());
        assert!(!fresh.wizard_done);
        assert_eq!(fresh.idle_seconds, DEFAULT_IDLE_SECONDS);
        drop(store);
        let reopened = ConfigStore::open(paths).unwrap();
        assert_eq!(reopened.get().host_id, fresh.host_id);
        assert!(reopened.get().udid.is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn update_if_rejects_stale_host_after_reset() {
        let dir = scratch("update-if");
        let paths = AppPaths::from_exe_dir(dir.clone()).unwrap();
        let store = ConfigStore::open(paths.clone()).unwrap();
        let old_host = store.get().host_id.clone();
        assert!(store
            .update_if(
                |s| s.host_id == old_host,
                |s| s.wifi_ip = "192.168.1.7".into(),
            )
            .unwrap());
        assert_eq!(store.get().wifi_ip, "192.168.1.7");
        let fresh = store.reset().unwrap();
        assert_ne!(fresh.host_id, old_host);
        assert!(fresh.wifi_ip.is_empty());

        // A connect task from the previous pairing finishing late must not
        // recreate the old phone's IP in the fresh settings tree.
        assert!(!store
            .update_if(
                |s| s.host_id == old_host,
                |s| s.wifi_ip = "192.168.1.7".into(),
            )
            .unwrap());
        assert!(store.get().wifi_ip.is_empty());
        drop(store);
        let reopened = ConfigStore::open(paths).unwrap();
        assert!(reopened.get().wifi_ip.is_empty());
        assert_eq!(reopened.get().host_id, fresh.host_id);

        // The new pairing identity still accepts its own writes.
        let new_host = reopened.get().host_id.clone();
        assert!(reopened
            .update_if(
                |s| s.host_id == new_host,
                |s| s.wifi_ip = "192.168.1.8".into(),
            )
            .unwrap());
        assert_eq!(reopened.get().wifi_ip, "192.168.1.8");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn idle_timeout_zero_is_always_on_and_short_values_normalize() {
        let dir = scratch("idle");
        let paths = AppPaths::from_exe_dir(dir.clone()).unwrap();
        let store = ConfigStore::open(paths.clone()).unwrap();
        assert_eq!(store.get().idle_seconds, DEFAULT_IDLE_SECONDS);
        store.update(|s| s.idle_seconds = 0).unwrap();
        drop(store);
        let again = ConfigStore::open(paths.clone()).unwrap();
        assert_eq!(again.get().idle_seconds, 0);
        drop(again);
        let raw = fs::read_to_string(paths.settings_file()).unwrap();
        let legacy = raw.replace("\"idle_seconds\": 0", "\"idle_seconds\": 50");
        fs::write(paths.settings_file(), legacy).unwrap();
        let migrated = ConfigStore::open(paths).unwrap();
        assert_eq!(migrated.get().idle_seconds, DEFAULT_IDLE_SECONDS);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn corrupt_settings_file_is_backed_up_and_replaced_with_defaults() {
        let dir = scratch("corrupt");
        let paths = AppPaths::from_exe_dir(dir.clone()).unwrap();
        let store = ConfigStore::open(paths.clone()).unwrap();
        let old_host = store.get().host_id;
        store
            .update(|s| {
                s.udid = "00008110-0011223344556677".into();
                s.wizard_done = true;
                s.tailscale_ip = "100.64.0.2".into();
                s.idle_seconds = 0;
            })
            .unwrap();
        drop(store);
        fs::write(paths.settings_file(), b"{not-json").unwrap();
        let recovered = ConfigStore::open(paths.clone()).unwrap();
        let s = recovered.get();
        assert_eq!(s.host_id.len(), 36);
        assert_ne!(s.host_id, old_host);
        assert!(s.udid.is_empty());
        assert!(!s.wizard_done);
        assert!(s.tailscale_ip.is_empty());
        assert_eq!(s.idle_seconds, DEFAULT_IDLE_SECONDS);
        let backup = dir.join("data").join("settings.json.corrupt");
        assert_eq!(fs::read(&backup).unwrap(), b"{not-json");
        // The healed file is valid on the next launch.
        drop(recovered);
        let again = ConfigStore::open(paths).unwrap();
        assert_eq!(again.get().host_id, s.host_id);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn failed_persist_leaves_memory_and_disk_unchanged() {
        let dir = scratch("persist-fail");
        let paths = AppPaths::from_exe_dir(dir.clone()).unwrap();
        let store = ConfigStore::open(paths.clone()).unwrap();
        store
            .update(|s| {
                s.udid = "KEEP".into();
                s.wifi_ip = "192.168.1.9".into();
            })
            .unwrap();
        let before = store.get();
        let before_disk = fs::read(paths.settings_file()).unwrap();
        // Make settings.json unwritable as a file by replacing it with a
        // directory: the atomic rename fails and nothing may commit in memory.
        fs::remove_file(paths.settings_file()).unwrap();
        fs::create_dir_all(paths.settings_file()).unwrap();

        assert!(store.update(|s| s.udid = "NEW".into()).is_err());
        assert_eq!(store.get().udid, before.udid);
        assert_eq!(store.get().wifi_ip, before.wifi_ip);

        assert!(store
            .update_if(
                |_| true,
                |s| {
                    s.udid = "NEW2".into();
                    s.wifi_ip = "10.0.0.1".into();
                },
            )
            .is_err());
        assert_eq!(store.get().udid, before.udid);
        assert_eq!(store.get().wifi_ip, before.wifi_ip);

        assert!(store.reset().is_err());
        assert_eq!(store.get().host_id, before.host_id);
        assert_eq!(store.get().udid, before.udid);

        // Restore the file and confirm update_if's predicate is still checked
        // before any write attempt happens.
        fs::remove_dir_all(paths.settings_file()).unwrap();
        fs::write(paths.settings_file(), &before_disk).unwrap();
        let applied = store
            .update_if(|s| s.host_id == "other", |s| s.udid = "STALE".into())
            .unwrap();
        assert!(!applied);
        assert_eq!(store.get().udid, before.udid);
        // No temp files left behind by the failed atomic writes.
        assert!(fs::read_dir(&paths.tmp).unwrap().next().is_none());
        let _ = fs::remove_dir_all(dir);
    }
}
