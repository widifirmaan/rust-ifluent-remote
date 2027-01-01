use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

use base64::Engine as _;
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rand::Rng as _;
use serde::{Deserialize, Serialize};

use crate::paths::AppPaths;

#[cfg(test)]
trait VaultTestExt {
    fn has_secrets_file(&self) -> bool;
}

#[cfg(test)]
impl VaultTestExt for Vault {
    fn has_secrets_file(&self) -> bool {
        self.paths.secrets_file().is_file()
    }
}

const MAGIC: &[u8; 5] = b"IFLT1";
const NONCE_LEN: usize = 24;
const KEY_LEN: usize = 32;

/// Secrets sealed on disk. Portability: the key lives beside the sealed file,
/// so moving the exe + data/ folder keeps every value readable on any PC.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Secrets {
    /// Single unlock credential: a 4–8 digit PIN or a full password; empty
    /// means no unlock credential is stored.
    #[serde(default)]
    pub secret: String,
    #[serde(default)]
    pub pin: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub pair_record_b64: String,
    #[serde(default)]
    pub rp_pairing_b64: String,
}

impl Secrets {
    pub fn pair_record(&self) -> Option<Vec<u8>> {
        decode_b64(&self.pair_record_b64)
    }
    pub fn rp_pairing(&self) -> Option<Vec<u8>> {
        decode_b64(&self.rp_pairing_b64)
    }
    pub fn unlock_secret(&self) -> Option<&str> {
        if !self.secret.is_empty() {
            Some(&self.secret)
        } else if !self.password.is_empty() {
            Some(&self.password)
        } else if !self.pin.is_empty() {
            Some(&self.pin)
        } else {
            None
        }
    }

    pub fn set_unlock_secret(&mut self, secret: &str) {
        self.secret = secret.to_string();
        // Clear legacy fields so a later read cannot pick an old credential.
        self.pin.clear();
        self.password.clear();
    }
}

fn decode_b64(s: &str) -> Option<Vec<u8>> {
    if s.is_empty() {
        return None;
    }
    base64::engine::general_purpose::STANDARD.decode(s).ok()
}

pub fn encode_b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Moves a damaged state file beside itself as `<name>.corrupt`. Best effort:
/// a failed rename (for example a locked file) still lets the caller overwrite
/// or replace the original path through its normal save path.
fn backup_file(path: &std::path::Path) {
    let mut backup = path.as_os_str().to_os_string();
    backup.push(".corrupt");
    let backup = PathBuf::from(backup);
    let _ = fs::remove_file(&backup);
    match fs::rename(path, &backup) {
        Ok(()) => tracing::warn!("salinan data rusak disimpan di {}", backup.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!("gagal memindahkan {}: {e}", path.display()),
    }
}

#[derive(Debug)]
pub enum VaultError {
    Io(std::io::Error),
    Corrupt,
    Crypto,
}

impl std::fmt::Display for VaultError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VaultError::Io(e) => write!(f, "vault io error: {e}"),
            VaultError::Corrupt => write!(f, "secrets file is corrupt"),
            VaultError::Crypto => write!(f, "secrets file failed authentication"),
        }
    }
}

impl std::error::Error for VaultError {}

pub struct Vault {
    paths: AppPaths,
    key: Mutex<[u8; KEY_LEN]>,
}

impl Vault {
    pub fn open(paths: AppPaths) -> Result<Self, String> {
        let key_path = paths.key_file();
        let key = if key_path.exists() {
            let bytes = fs::read(&key_path)
                .map_err(|e| format!("Cannot read {}: {e}", key_path.display()))?;
            if bytes.len() != KEY_LEN {
                // A truncated/oversized key cannot decrypt any existing
                // secrets. Preserve the damaged file for inspection and issue
                // a fresh key so the app can still start and re-pair instead
                // of bricking startup with a message box.
                tracing::warn!(
                    "{} rusak ({} byte, seharusnya {KEY_LEN}); menyimpan salinan dan membuat kunci baru",
                    key_path.display(),
                    bytes.len()
                );
                backup_file(&key_path);
                let mut key = [0u8; KEY_LEN];
                rand::rng().fill_bytes(&mut key);
                paths
                    .write_atomic(&key_path, &key)
                    .map_err(|e| format!("Cannot create {}: {e}", key_path.display()))?;
                key
            } else {
                let mut key = [0u8; KEY_LEN];
                key.copy_from_slice(&bytes);
                key
            }
        } else {
            let mut key = [0u8; KEY_LEN];
            rand::rng().fill_bytes(&mut key);
            paths
                .write_atomic(&key_path, &key)
                .map_err(|e| format!("Cannot create {}: {e}", key_path.display()))?;
            key
        };
        Ok(Self {
            paths,
            key: Mutex::new(key),
        })
    }

    /// Generates a fresh encryption key and removes `secrets.enc`. Called
    /// after a re-pair wipe so old pairing records and unlock credentials can
    /// never be read again, even if a stale ciphertext file reappears.
    pub fn reset(&self) -> Result<(), String> {
        // Hold the key lock across key write + secrets removal so a concurrent
        // save/load cannot observe the new key with the old ciphertext (or
        // write old-key ciphertext after the reset).
        let mut key_guard = self.key.lock().unwrap();
        let mut key = [0u8; KEY_LEN];
        rand::rng().fill_bytes(&mut key);
        let key_path = self.paths.key_file();
        self.paths
            .write_atomic(&key_path, &key)
            .map_err(|e| format!("Cannot write {}: {e}", key_path.display()))?;
        *key_guard = key;
        match fs::remove_file(self.paths.secrets_file()) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!(
                "Cannot remove {}: {e}",
                self.paths.secrets_file().display()
            )),
        }
    }

    pub fn load(&self) -> Result<Secrets, VaultError> {
        let key_guard = self.key.lock().unwrap();
        let path = self.paths.secrets_file();
        if !path.exists() {
            return Ok(Secrets::default());
        }
        let raw = fs::read(&path).map_err(VaultError::Io)?;
        if raw.len() < MAGIC.len() + NONCE_LEN + 16 || &raw[..MAGIC.len()] != MAGIC {
            return Err(VaultError::Corrupt);
        }
        let nonce = XNonce::from_slice(&raw[MAGIC.len()..MAGIC.len() + NONCE_LEN]);
        let cipher = XChaCha20Poly1305::new((&*key_guard).into());
        let plain = cipher
            .decrypt(nonce, &raw[MAGIC.len() + NONCE_LEN..])
            .map_err(|_| VaultError::Crypto)?;
        serde_json::from_slice(&plain).map_err(|_| VaultError::Corrupt)
    }

    /// Loads secrets for a fresh USB pairing. If the ciphertext is corrupt or
    /// was sealed with a different key (for example after `key.bin` was
    /// repaired or restored from another PC), the unreadable file is moved
    /// aside and an empty record is returned so the new pairing can be saved
    /// instead of failing forever. I/O errors still propagate: an unreadable
    /// disk/permission problem must not be mistaken for an absent pairing.
    pub fn load_for_repair(&self) -> Result<Secrets, VaultError> {
        match self.load() {
            Ok(secrets) => Ok(secrets),
            Err(e @ (VaultError::Corrupt | VaultError::Crypto)) => {
                let path = self.paths.secrets_file();
                tracing::warn!(
                    "{} tidak bisa dibaca ({e}); pairing baru akan menggantikannya",
                    path.display()
                );
                backup_file(&path);
                Ok(Secrets::default())
            }
            Err(e) => Err(e),
        }
    }

    pub fn save(&self, secrets: &Secrets) -> Result<(), VaultError> {
        let key_guard = self.key.lock().unwrap();
        let plain = serde_json::to_vec(secrets).map_err(|_| VaultError::Corrupt)?;
        let mut nonce_bytes = [0u8; NONCE_LEN];
        rand::rng().fill_bytes(&mut nonce_bytes);
        let nonce = XNonce::from_slice(&nonce_bytes);
        let cipher = XChaCha20Poly1305::new((&*key_guard).into());
        let sealed = cipher.encrypt(nonce, plain.as_ref()).map_err(|_| VaultError::Crypto)?;
        let mut out = Vec::with_capacity(MAGIC.len() + NONCE_LEN + sealed.len());
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&sealed);
        self.paths
            .write_atomic(&self.paths.secrets_file(), &out)
            .map_err(VaultError::Io)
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
        let dir = std::env::temp_dir().join(format!("ifluent-vault-{tag}-{stamp}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample() -> Secrets {
        Secrets {
            secret: "123456".into(),
            pin: "123456".into(),
            password: "hunter2".into(),
            pair_record_b64: encode_b64(b"pair-record-bytes"),
            rp_pairing_b64: encode_b64(b"rp-pairing-bytes"),
        }
    }

    #[test]
    fn roundtrip_survives_reopen() {
        let dir = scratch("roundtrip");
        let paths = AppPaths::from_exe_dir(dir.clone()).unwrap();
        let vault = Vault::open(paths.clone()).unwrap();
        assert!(!vault.has_secrets_file());
        vault.save(&sample()).unwrap();
        assert!(vault.has_secrets_file());
        drop(vault);
        // Simulates moving exe + data/ to another PC: reopen from disk only.
        let reopened = Vault::open(paths).unwrap();
        let loaded = reopened.load().unwrap();
        assert_eq!(loaded.secret, "123456");
        assert_eq!(loaded.unlock_secret(), Some("123456"));
        assert_eq!(loaded.pin, "123456");
        assert_eq!(loaded.password, "hunter2");
        assert_eq!(decode_b64(&loaded.pair_record_b64).unwrap(), b"pair-record-bytes");
        assert_eq!(loaded.rp_pairing().unwrap(), b"rp-pairing-bytes");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn wrong_key_fails_authentication() {
        let dir = scratch("wrongkey");
        let paths = AppPaths::from_exe_dir(dir.clone()).unwrap();
        let vault = Vault::open(paths.clone()).unwrap();
        vault.save(&sample()).unwrap();
        fs::write(paths.key_file(), [7u8; 32]).unwrap();
        let other = Vault::open(paths).unwrap();
        assert!(matches!(other.load(), Err(VaultError::Crypto)));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn tampered_ciphertext_is_rejected() {
        let dir = scratch("tamper");
        let paths = AppPaths::from_exe_dir(dir.clone()).unwrap();
        let vault = Vault::open(paths.clone()).unwrap();
        vault.save(&sample()).unwrap();
        let mut raw = fs::read(paths.secrets_file()).unwrap();
        let last = raw.len() - 1;
        raw[last] ^= 0x40;
        fs::write(paths.secrets_file(), &raw).unwrap();
        assert!(matches!(vault.load(), Err(VaultError::Crypto)));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn reset_replaces_key_and_removes_secrets() {
        let dir = scratch("reset");
        let paths = AppPaths::from_exe_dir(dir.clone()).unwrap();
        let vault = Vault::open(paths.clone()).unwrap();
        vault.save(&sample()).unwrap();
        let old_key = fs::read(paths.key_file()).unwrap();
        vault.reset().unwrap();
        assert!(!paths.secrets_file().exists());
        assert_ne!(fs::read(paths.key_file()).unwrap(), old_key);
        assert_eq!(vault.load().unwrap().unlock_secret(), None);
        drop(vault);
        let reopened = Vault::open(paths).unwrap();
        assert_eq!(reopened.load().unwrap().rp_pairing(), None);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn missing_secrets_file_is_empty_default() {
        let dir = scratch("missing");
        let paths = AppPaths::from_exe_dir(dir.clone()).unwrap();
        let vault = Vault::open(paths).unwrap();
        let loaded = vault.load().unwrap();
        assert!(loaded.pin.is_empty());
        assert_eq!(loaded.unlock_secret(), None);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn damaged_key_is_backed_up_and_replaced_instead_of_bricking_startup() {
        let dir = scratch("badkey");
        let paths = AppPaths::from_exe_dir(dir.clone()).unwrap();
        fs::write(paths.key_file(), b"short").unwrap();
        let vault = Vault::open(paths.clone()).unwrap();
        let new_key = fs::read(paths.key_file()).unwrap();
        assert_eq!(new_key.len(), KEY_LEN);
        assert_ne!(new_key, b"short");
        let backup = dir.join("data").join("key.bin.corrupt");
        assert_eq!(fs::read(&backup).unwrap(), b"short");
        // A valid re-seal with the new key works despite the old damage.
        vault.save(&sample()).unwrap();
        assert_eq!(vault.load().unwrap().unlock_secret(), Some("123456"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn load_for_repair_quarantines_unreadable_secrets_so_pairing_can_replace_them() {
        let dir = scratch("repair");
        let paths = AppPaths::from_exe_dir(dir.clone()).unwrap();
        let vault = Vault::open(paths.clone()).unwrap();
        vault.save(&sample()).unwrap();
        fs::write(paths.secrets_file(), b"garbage").unwrap();
        assert!(matches!(vault.load(), Err(VaultError::Corrupt)));

        let previous = vault.load_for_repair().unwrap();
        assert_eq!(previous.unlock_secret(), None);
        assert_eq!(previous.rp_pairing(), None);
        let backup = dir.join("data").join("secrets.enc.corrupt");
        assert_eq!(fs::read(&backup).unwrap(), b"garbage");

        let fresh = Secrets {
            pair_record_b64: encode_b64(b"new-pair"),
            rp_pairing_b64: encode_b64(b"new-rp"),
            ..Default::default()
        };
        vault.save(&fresh).unwrap();
        let loaded = vault.load().unwrap();
        assert_eq!(loaded.pair_record().unwrap(), b"new-pair");
        assert_eq!(loaded.rp_pairing().unwrap(), b"new-rp");

        // A wrong-key ciphertext is handled the same way as corruption.
        fs::write(paths.key_file(), [9u8; 32]).unwrap();
        let other = Vault::open(paths).unwrap();
        assert!(matches!(other.load(), Err(VaultError::Crypto)));
        assert_eq!(other.load_for_repair().unwrap().unlock_secret(), None);
        let _ = fs::remove_dir_all(dir);
    }
}
