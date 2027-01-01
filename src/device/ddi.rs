//! Installs the iOS 27 Developer Disk Image cryptex over the RSD tunnel.
//!
//! The CoreDevice daemons (`deviceinfo`, `displayservice`, `hid.indigo`, ...)
//! are only advertised once this cryptex is installed. The DDI assets are
//! embedded in the executable (same build pymobiledevice3 pins as
//! `LATEST_DDI_BUILD_ID` in its `cryptexd.py`) and unpacked on demand into
//! `data/ddi/<build>/`; nothing is downloaded at runtime. The personalized
//! cryptex persists on the iPhone until a software update.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use idevice::cryptexd::{install_ddi, installed_ddi, Cryptex1Assets, CryptexdClient};
use idevice::tss::select_cryptex_build_identity;
use idevice::IdeviceSocket;
use sha2::{Digest, Sha256};

use super::Session;

/// RSD service that personalizes and installs cryptexes; only advertised when
/// Developer Mode is on.
pub const SERVICE_NAME: &str = "com.apple.security.cryptexd.remote";
const DDI_IDENTIFIER: &str = "com.apple.MobileAsset.DDI";
const DDI_BUILD_ID: &str = "27C47";
const MANIFEST_NAME: &str = "BuildManifest.plist";

struct AssetFile {
    name: &'static str,
    /// Build identity manifest key for payloads; `None` for the manifest itself.
    key: Option<&'static str>,
    bytes: &'static [u8],
    size: u64,
    sha256: &'static str,
}

const MANIFEST_FILE: AssetFile = AssetFile {
    name: MANIFEST_NAME,
    key: None,
    bytes: include_bytes!("../vendor/ddi/27C47/BuildManifest.plist"),
    size: 804_097,
    sha256: "82dfaea6380c3c4e4c9f2d367b0f8524d3ccf3669ad5ce7d4a4f84b9daed61cb",
};

const PAYLOAD_FILES: [AssetFile; 4] = [
    AssetFile {
        name: "Image.dmg",
        key: Some("Cryptex1,GenericDmg"),
        bytes: include_bytes!("../vendor/ddi/27C47/Image.dmg"),
        size: 19_717_632,
        sha256: "e4b0de4bdf85edaacd01da60813e19aace08c727acb4ceb0e5309c7a3d2d8cea",
    },
    AssetFile {
        name: "Image.dmg.trustcache",
        key: Some("Cryptex1,GenericTrustCache"),
        bytes: include_bytes!("../vendor/ddi/27C47/Image.dmg.trustcache"),
        size: 1_983,
        sha256: "d679b8aba65c3b38a0effb50c6e64865bcf83501bf614e212bd1343731b540ba",
    },
    AssetFile {
        name: "Image.dmg.cryptex_info",
        key: Some("Cryptex1,CryptexInfoPlist"),
        bytes: include_bytes!("../vendor/ddi/27C47/Image.dmg.cryptex_info"),
        size: 428,
        sha256: "d4cc2a0ac05e7df055e508a121188f046e0c811fb51df3196b47fa6d27631dfc",
    },
    AssetFile {
        name: "Image.dmg.root_hash",
        key: Some("Cryptex1,GenericVolume"),
        bytes: include_bytes!("../vendor/ddi/27C47/Image.dmg.root_hash"),
        size: 229,
        sha256: "757685da3dbc0d572682359ae9fb6ddcc53bf46f9af178359d55a03c6d40f500",
    },
];

/// True when the tunnel advertises `cryptexd`, i.e. the device can install a
/// DDI. Without it Developer Mode is off or iOS is older than 27.
pub fn available(session: &Session) -> bool {
    session.service_port(SERVICE_NAME).is_some()
}

/// Makes sure the Developer Disk Image cryptex is installed on the device.
///
/// With `replace == false` an already installed DDI is left alone. With
/// `replace == true` it is uninstalled and installed again, which recovers a
/// cryptex whose image was unmounted while the cryptex stayed installed.
/// Installing requires internet on the PC for Apple's TSS personalization.
pub async fn ensure(
    session: &Session,
    ddi_root: &Path,
    replace: bool,
    progress: &(dyn Fn(&str) + Send + Sync),
    cancel: &AtomicBool,
) -> Result<(), String> {
    let check_cancel = || -> Result<(), String> {
        if cancel.load(Ordering::Relaxed) {
            Err("Pemasangan DDI dibatalkan.".to_string())
        } else {
            Ok(())
        }
    };
    check_cancel()?;
    let mut adapter = session.adapter.clone();
    let mut handshake = session.handshake.clone();
    let installed = installed_ddi(&mut adapter, &mut handshake)
        .await
        .map_err(|e| format!("cryptexd tidak bisa membaca daftar DDI: {e}"))?;
    check_cancel()?;
    if installed.is_some() && !replace {
        return Ok(());
    }

    let assets = load_assets(ddi_root, progress, cancel).await?;
    check_cancel()?;

    if installed.is_some() {
        if !cancel.load(Ordering::Relaxed) {
            progress("Memasang ulang Developer Disk Image...");
        }
        check_cancel()?;
        let mut adapter = session.adapter.clone();
        let mut handshake = session.handshake.clone();
        let client = handshake
            .connect::<CryptexdClient<IdeviceSocket>>(&mut adapter)
            .await
            .map_err(|e| format!("cryptexd tidak bisa dihubungi: {e}"))?;
        check_cancel()?;
        client
            .uninstall(DDI_IDENTIFIER, None)
            .await
            .map_err(|e| format!("gagal melepas DDI lama: {e}"))?;
        check_cancel()?;
    }

    if !cancel.load(Ordering::Relaxed) {
        progress("Memasang Developer Disk Image ke iPhone...");
    }
    check_cancel()?;
    let mut adapter = session.adapter.clone();
    let mut handshake = session.handshake.clone();
    let installed = install_ddi(&mut adapter, &mut handshake, &assets)
        .await
        .map_err(|e| format!("cryptexd menolak pemasangan DDI: {e}"))?;
    check_cancel()?;
    tracing::info!(
        "Developer Disk Image terpasang: {} {}",
        installed.identifier,
        installed.version
    );
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn verify_asset(file: &AssetFile, bytes: &[u8]) -> Result<(), String> {
    if bytes.len() as u64 != file.size {
        return Err(format!(
            "ukuran {} tidak sesuai ({} dari {} byte)",
            file.name,
            bytes.len(),
            file.size
        ));
    }
    if sha256_hex(bytes) != file.sha256 {
        return Err(format!("checksum {} tidak sesuai", file.name));
    }
    Ok(())
}

fn manifest_payload_path<'a>(identity: &'a plist::Dictionary, key: &str) -> Option<&'a str> {
    identity
        .get("Manifest")?
        .as_dictionary()?
        .get(key)?
        .as_dictionary()?
        .get("Info")?
        .as_dictionary()?
        .get("Path")?
        .as_string()
}

/// Rejects a manifest whose build is not the pinned DDI or whose payload
/// paths are not the four plain file names in our cache directory. A relative
/// path escaping the cache must never reach `Cryptex1Assets::load`.
fn validate_manifest(manifest_bytes: &[u8], source: &str) -> Result<(), String> {
    let manifest: plist::Dictionary = plist::from_bytes(manifest_bytes)
        .map_err(|e| format!("{source}: BuildManifest tidak valid: {e}"))?;
    let build = manifest
        .get("ProductBuildVersion")
        .and_then(|v| v.as_string())
        .unwrap_or("");
    if build != DDI_BUILD_ID {
        return Err(format!(
            "{source}: ProductBuildVersion {build} bukan {DDI_BUILD_ID}"
        ));
    }
    let identity = select_cryptex_build_identity(&manifest)
        .map_err(|e| format!("{source}: identitas cryptex tidak ditemukan: {e}"))?;
    for file in &PAYLOAD_FILES {
        let key = file.key.unwrap_or_default();
        let declared = manifest_payload_path(identity, key);
        if declared != Some(file.name) {
            return Err(format!(
                "{source}: path payload {key} tidak sesuai ({declared:?})"
            ));
        }
    }
    Ok(())
}

/// Verifies every cached file against its pinned size and checksum, then lets
/// idevice parse the manifest into the asset bundle it installs.
async fn load_verified(dir: &Path) -> Result<Cryptex1Assets, String> {
    let manifest = std::fs::read(dir.join(MANIFEST_NAME))
        .map_err(|e| format!("cache DDI tidak lengkap ({MANIFEST_NAME}): {e}"))?;
    verify_asset(&MANIFEST_FILE, &manifest)?;
    validate_manifest(&manifest, MANIFEST_NAME)?;
    for file in &PAYLOAD_FILES {
        let bytes = std::fs::read(dir.join(file.name))
            .map_err(|e| format!("cache DDI tidak lengkap ({}): {e}", file.name))?;
        verify_asset(file, &bytes)?;
    }
    Cryptex1Assets::load(dir)
        .await
        .map_err(|e| format!("aset DDI tidak bisa dibaca: {e}"))
}

fn cancel_check(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        Err("Pemasangan DDI dibatalkan.".to_string())
    } else {
        Ok(())
    }
}

async fn load_assets(
    ddi_root: &Path,
    progress: &(dyn Fn(&str) + Send + Sync),
    cancel: &AtomicBool,
) -> Result<Cryptex1Assets, String> {
    cancel_check(cancel)?;
    let cache_dir = ddi_root.join(DDI_BUILD_ID);
    if cache_dir.is_dir() {
        match load_verified(&cache_dir).await {
            Ok(assets) => {
                cancel_check(cancel)?;
                return Ok(assets);
            }
            Err(e) => {
                cancel_check(cancel)?;
                tracing::warn!("cache DDI tidak valid, mengekstrak ulang dari exe: {e}");
            }
        }
    }
    cancel_check(cancel)?;
    progress("Menyiapkan Developer Disk Image dari aplikasi...");
    cancel_check(cancel)?;
    unpack_embedded(ddi_root, cancel).await
}

const DDI_WRITE_CHUNK: usize = 256 * 1024;

/// Writes `bytes` in chunks, checking the cancel flag before every chunk so a
/// re-pair wipe is not blocked behind a multi-hundred-MB synchronous write.
/// Returns `Ok(false)` when cancelled; the caller removes the staging dir.
fn write_chunked(path: &Path, bytes: &[u8], cancel: &AtomicBool) -> Result<bool, String> {
    write_chunked_with(path, bytes, DDI_WRITE_CHUNK, || {
        cancel.load(Ordering::Relaxed)
    })
}

fn write_chunked_with(
    path: &Path,
    bytes: &[u8],
    chunk: usize,
    mut cancelled: impl FnMut() -> bool,
) -> Result<bool, String> {
    use std::io::Write as _;
    let mut file = std::fs::File::create(path)
        .map_err(|e| format!("gagal menulis {}: {e}", path.display()))?;
    let mut off = 0usize;
    while off < bytes.len() {
        if cancelled() {
            return Ok(false);
        }
        let end = (off + chunk.max(1)).min(bytes.len());
        file.write_all(&bytes[off..end])
            .map_err(|e| format!("gagal menulis {}: {e}", path.display()))?;
        off = end;
    }
    file.sync_all()
        .map_err(|e| format!("gagal menulis {}: {e}", path.display()))?;
    Ok(!cancelled())
}

/// Writes the embedded DDI into a staging directory inside `data/ddi`, writes
/// the manifest last and only then swaps the complete cache into place, so an
/// interrupted extraction never leaves a half cache that looks valid.
///
/// The whole mutation runs under `paths::lock_data_disk()` and re-checks the
/// cancel flag after taking the lock: a re-pair wipe either runs before this
/// block (the helper then aborts without creating `data/ddi`) or after it (the
/// wipe removes the finished cache). Cancellation mid-write removes staging.
async fn unpack_embedded(
    ddi_root: &Path,
    cancel: &AtomicBool,
) -> Result<Cryptex1Assets, String> {
    verify_asset(&MANIFEST_FILE, MANIFEST_FILE.bytes)?;
    validate_manifest(MANIFEST_FILE.bytes, MANIFEST_NAME)?;
    for file in &PAYLOAD_FILES {
        verify_asset(file, file.bytes)?;
    }
    let cache_dir = ddi_root.join(DDI_BUILD_ID);
    {
        let _disk = crate::paths::lock_data_disk();
        cancel_check(cancel)?;
        std::fs::create_dir_all(ddi_root).map_err(|e| format!("folder DDI gagal dibuat: {e}"))?;
        let staging = ddi_root.join(format!("tmp-{DDI_BUILD_ID}"));
        if staging.exists() {
            let _ = std::fs::remove_dir_all(&staging);
        }
        cancel_check(cancel)?;
        std::fs::create_dir_all(&staging)
            .map_err(|e| format!("folder ekstraksi DDI gagal dibuat: {e}"))?;
        let staged = (|| -> Result<(), String> {
            for file in &PAYLOAD_FILES {
                cancel_check(cancel)?;
                if !write_chunked(&staging.join(file.name), file.bytes, cancel)? {
                    return Err("Pemasangan DDI dibatalkan.".to_string());
                }
            }
            cancel_check(cancel)?;
            if !write_chunked(&staging.join(MANIFEST_NAME), MANIFEST_FILE.bytes, cancel)? {
                return Err("Pemasangan DDI dibatalkan.".to_string());
            }
            cancel_check(cancel)
        })();
        if let Err(e) = staged {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(e);
        }
        if cache_dir.exists() {
            if let Err(e) = std::fs::remove_dir_all(&cache_dir) {
                let _ = std::fs::remove_dir_all(&staging);
                return Err(format!("cache DDI lama gagal dihapus: {e}"));
            }
        }
        if let Err(e) = cancel_check(cancel) {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(e);
        }
        if let Err(e) = std::fs::rename(&staging, &cache_dir) {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(format!("cache DDI gagal dipindahkan: {e}"));
        }
        if cancel.load(Ordering::Relaxed) {
            let _ = std::fs::remove_dir_all(&cache_dir);
            return Err("Pemasangan DDI dibatalkan.".to_string());
        }
    }
    cancel_check(cancel)?;
    load_verified(&cache_dir).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest_bytes(build: &str, dmg_path: &str) -> Vec<u8> {
        let mut entries = plist::Dictionary::new();
        for file in &PAYLOAD_FILES {
            let key = file.key.unwrap_or_default();
            let path = if key == "Cryptex1,GenericDmg" {
                dmg_path
            } else {
                file.name
            };
            let mut info = plist::Dictionary::new();
            info.insert("Path".into(), plist::Value::String(path.to_string()));
            let mut entry = plist::Dictionary::new();
            entry.insert("Info".into(), plist::Value::Dictionary(info));
            entries.insert(key.into(), plist::Value::Dictionary(entry));
        }
        let mut identity_info = plist::Dictionary::new();
        identity_info.insert(
            "Variant".into(),
            plist::Value::String("iOS Customer Developer Disk Image Cryptex".into()),
        );
        let mut identity = plist::Dictionary::new();
        identity.insert("Info".into(), plist::Value::Dictionary(identity_info));
        identity.insert("Manifest".into(), plist::Value::Dictionary(entries));

        let mut root = plist::Dictionary::new();
        root.insert(
            "BuildIdentities".into(),
            plist::Value::Array(vec![plist::Value::Dictionary(identity)]),
        );
        root.insert(
            "ProductBuildVersion".into(),
            plist::Value::String(build.to_string()),
        );
        let mut out = Vec::new();
        plist::to_writer_xml(&mut out, &plist::Value::Dictionary(root)).unwrap();
        out
    }

    #[test]
    fn embedded_assets_match_pinned_versions() {
        verify_asset(&MANIFEST_FILE, MANIFEST_FILE.bytes).unwrap();
        validate_manifest(MANIFEST_FILE.bytes, "embedded").unwrap();
        for file in &PAYLOAD_FILES {
            verify_asset(file, file.bytes).unwrap();
        }
    }

    #[test]
    fn accepts_manifest_with_pinned_build_and_plain_payload_paths() {
        let bytes = manifest_bytes(DDI_BUILD_ID, "Image.dmg");
        assert!(validate_manifest(&bytes, "test").is_ok());
    }

    #[test]
    fn rejects_manifest_with_other_build() {
        let bytes = manifest_bytes("27A1234", "Image.dmg");
        let err = validate_manifest(&bytes, "test").unwrap_err();
        assert!(err.contains("27A1234"), "{err}");
    }

    #[test]
    fn rejects_manifest_payload_escaping_cache() {
        let bytes = manifest_bytes(DDI_BUILD_ID, "../Image.dmg");
        let err = validate_manifest(&bytes, "test").unwrap_err();
        assert!(err.contains("GenericDmg"), "{err}");
    }

    #[test]
    fn sha256_hex_matches_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn verify_asset_rejects_wrong_size_and_checksum() {
        let file = AssetFile {
            name: "a.bin",
            key: None,
            bytes: b"abc",
            size: 3,
            sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        };
        assert!(verify_asset(&file, b"abc").is_ok());
        assert!(verify_asset(&file, b"ab").unwrap_err().contains("ukuran"));
        assert!(verify_asset(&file, b"abd").unwrap_err().contains("checksum"));
    }

    #[tokio::test]
    async fn cancelled_extraction_leaves_no_cache_or_staging() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("ifluent-ddi-cancel-{stamp}"));
        let ddi_root = dir.join("data").join("ddi");
        std::fs::create_dir_all(&ddi_root).unwrap();

        // Cancelled before extraction starts: nothing is written.
        let cancel = AtomicBool::new(true);
        let err = load_assets(&ddi_root, &|_| {}, &cancel).await.unwrap_err();
        assert!(err.contains("dibatalkan"), "{err}");
        assert!(!ddi_root.join(DDI_BUILD_ID).exists());
        assert!(!ddi_root.join(format!("tmp-{DDI_BUILD_ID}")).exists());

        // Cancelled from the progress callback right before unpack: the helper
        // must not create the cache or leave staging behind.
        let cancel = AtomicBool::new(false);
        let progress = |_: &str| cancel.store(true, Ordering::Relaxed);
        let err = load_assets(&ddi_root, &progress, &cancel).await.unwrap_err();
        assert!(err.contains("dibatalkan"), "{err}");
        assert!(!ddi_root.join(DDI_BUILD_ID).exists());
        assert!(!ddi_root.join(format!("tmp-{DDI_BUILD_ID}")).exists());

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn write_chunked_stops_on_cancel_between_chunks() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("ifluent-ddi-write-{stamp}"));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("payload.bin");

        // Pre-cancelled: the file is created but no bytes are written.
        let cancel = AtomicBool::new(true);
        assert!(!write_chunked(&target, &[1u8; 1024], &cancel).unwrap());
        assert_eq!(std::fs::metadata(&target).unwrap().len(), 0);

        // Cancelled after the second chunk: two chunks are on disk when the
        // helper observes the flag before the third chunk.
        let mut checks = 0usize;
        let completed = write_chunked_with(&target, &[2u8; 4096], 1024, || {
            checks += 1;
            checks > 2
        })
        .unwrap();
        assert!(!completed);
        assert_eq!(std::fs::metadata(&target).unwrap().len(), 2048);

        // Not cancelled: full payload written.
        let done = write_chunked_with(&target, &[3u8; 3000], 1024, || false).unwrap();
        assert!(done);
        assert_eq!(std::fs::metadata(&target).unwrap().len(), 3000);
        let _ = std::fs::remove_dir_all(dir);
    }
}
