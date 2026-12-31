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
    pub clipboard_sync: bool,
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
            clipboard_sync: true,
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
            serde_json::from_slice::<Settings>(&raw)
                .map_err(|e| format!("{} is invalid: {e}", file.display()))?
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
        store.persist()?;
        Ok(store)
    }

    pub fn paths(&self) -> &AppPaths {
        &self.paths
    }

    pub fn get(&self) -> Settings {
        self.inner.lock().unwrap().clone()
    }

    pub fn update<F: FnOnce(&mut Settings)>(&self, f: F) -> Result<Settings, String> {
        {
            let mut guard = self.inner.lock().unwrap();
            f(&mut guard);
        }
        self.persist()?;
        Ok(self.get())
    }

    /// Restores defaults with a brand-new host identity and writes them to
    /// `settings.json`. Used by re-pair after `data/` has been wiped.
    pub fn reset(&self) -> Result<Settings, String> {
        {
            let mut guard = self.inner.lock().unwrap();
            *guard = Settings {
                host_id: uuid::Uuid::new_v4().to_string().to_uppercase(),
                ..Settings::default()
            };
        }
        self.persist()?;
        Ok(self.get())
    }

    fn persist(&self) -> Result<(), String> {
        let settings = self.get();
        let mut raw = serde_json::to_vec_pretty(&settings).map_err(|e| e.to_string())?;
        raw.push(b'\n');
        self.paths
            .write_atomic(&self.paths.settings_file(), &raw)
            .map_err(|e| format!("Cannot write settings: {e}"))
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
                s.clipboard_sync = false;
            })
            .unwrap();
        drop(store);
        let again = ConfigStore::open(paths).unwrap();
        let s = again.get();
        assert_eq!(s.udid, "00008110-0011223344556677");
        assert!(s.wizard_done);
        assert!(!s.clipboard_sync);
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
                s.clipboard_sync = false;
            })
            .unwrap();
        let fresh = store.reset().unwrap();
        assert_eq!(fresh.host_id.len(), 36);
        assert_ne!(fresh.host_id, old_host);
        assert!(fresh.udid.is_empty());
        assert!(fresh.wifi_ip.is_empty());
        assert!(!fresh.wizard_done);
        assert_eq!(fresh.idle_seconds, DEFAULT_IDLE_SECONDS);
        assert!(fresh.clipboard_sync);
        drop(store);
        let reopened = ConfigStore::open(paths).unwrap();
        assert_eq!(reopened.get().host_id, fresh.host_id);
        assert!(reopened.get().udid.is_empty());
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
}
