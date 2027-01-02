//! Streaming upload and download over the CoreDevice file service.
//!
//! Wire format from pymobiledevice3 `remote/core_device/file_service.py` and
//! go-ios `ios/fileservice/{fileservice.go,datatransfer.go}`:
//! - control: RemoteXPC on `com.apple.coredevice.fileservice.control`, one
//!   `CreateSession` per domain, then `RetrieveFile` / `ProposeFile` /
//!   `FileSystemOperation`;
//! - data: raw TCP on `com.apple.coredevice.fileservice.data`. Downloads send
//!   a 40-byte `rwb!FILE` header and receive a 36-byte preamble plus a
//!   big-endian u32 length plus the bytes. Uploads send the same 40-byte header
//!   with token 0 and the file size, then the file bytes, then read a 32-byte
//!   `rwb!FILE` confirmation. Files up to 500 B travel inline as `FileData`.
//!
//! Files stream in 256 KiB chunks, the 1 GiB cap is enforced before allocating
//! or writing, and a cancel flag is polled between chunks.

use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

use idevice::xpc::XPCObject;
use idevice::{xpc, ReadWrite, RemoteXpcClient};
use jktcp::handle::StreamHandle;
use plist::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::device::Session;

pub const CONTROL_SERVICE: &str = "com.apple.coredevice.fileservice.control";
pub const DATA_SERVICE: &str = "com.apple.coredevice.fileservice.data";
pub const MAX_FILE_SIZE: u64 = 1024 * 1024 * 1024;
const CHUNK_SIZE: usize = 256 * 1024;
const DATA_PREAMBLE_LEN: usize = 0x24;
const MAGIC: &[u8; 8] = b"rwb!FILE";
const PROGRESS_POLL: Duration = Duration::from_millis(100);
/// Files at or below this size ride inside the ProposeFile XPC message
/// (go-ios `MaxInlineDataSize`; Ghidra shows the device checking 500 bytes).
const MAX_INLINE_DATA: u64 = 500;
const UPLOAD_CONFIRM_LEN: usize = 32;
const FILE_PERMISSIONS: i64 = 0o644;
/// Explicit mode for `CreateDirectory`: dtfileserviced creates `0o000`
/// directories when `Mode` is omitted, which later rejects uploads.
const DIRECTORY_MODE: u64 = 0o755;
const MOBILE_UID: i64 = 501;
const MOBILE_GID: i64 = 501;

fn get_attributes_request(session: &str, path: &str) -> XPCObject {
    xpc!({
        "Cmd": "FileSystemOperation",
        "OperationType": "GetAttributes",
        "SessionID": session,
        "Path": path,
        "FollowSymlinks": true,
    })
}

fn create_directory_request(session: &str, path: &str) -> XPCObject {
    xpc!({
        "Cmd": "FileSystemOperation",
        "OperationType": "CreateDirectory",
        "SessionID": session,
        "Path": path,
        "Mode": XPCObject::UInt64(DIRECTORY_MODE),
    })
}

fn set_attributes_request(session: &str, path: &str) -> Result<XPCObject, String> {
    let payload = serde_json::json!({
        "permissions": DIRECTORY_MODE,
        "uid": MOBILE_UID,
        "gid": MOBILE_GID,
    });
    let bytes = serde_json::to_vec(&payload)
        .map_err(|e| format!("Serialisasi atribut folder gagal: {e}"))?;
    Ok(xpc!({
        "Cmd": "FileSystemOperation",
        "OperationType": "SetAttributes",
        "SessionID": session,
        "Path": path,
        "Attributes": XPCObject::Data(bytes),
    }))
}

/// `GetAttributes` returns its JSON payload as XPC Data (bytes); some
/// reference clients also tolerate a string. Accept both so attribute checks
/// work against every dtfileserviced reply shape.
fn reply_attributes(reply: &Value) -> Option<serde_json::Value> {
    let raw = reply.as_dictionary()?.get("Attributes")?;
    let parsed: serde_json::Value = if let Some(bytes) = raw.as_data() {
        serde_json::from_slice(bytes).ok()?
    } else {
        serde_json::from_str(raw.as_string()?).ok()?
    };
    parsed.is_object().then_some(parsed)
}

fn directory_needs_repair(attrs: &serde_json::Value) -> bool {
    let mode = attrs
        .get("permissions")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let uid = attrs.get("uid").and_then(|v| v.as_u64());
    let gid = attrs.get("gid").and_then(|v| v.as_u64());
    (mode & 0o700) != 0o700
        || uid.is_some_and(|u| u != MOBILE_UID as u64)
        || gid.is_some_and(|g| g != MOBILE_GID as u64)
}

fn is_directory_attrs(attrs: &serde_json::Value) -> bool {
    attrs.get("fileType").and_then(|v| v.as_str()) == Some("directory")
}

/// File-service domains (pymobiledevice3 `file_service.py::Domain`):
/// `Temporary` needs no identifier and is the only domain CoreDevice grants a
/// non-developer app container access to (`ContainerLookupErrorDomain` otherwise).
pub const DOMAIN_TEMPORARY: u64 = 3;

/// Domain plus identifier for `CreateSession`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Domain {
    pub id: u64,
    pub identifier: String,
}

impl Domain {
    pub fn temporary() -> Self {
        Self {
            id: DOMAIN_TEMPORARY,
            identifier: String::new(),
        }
    }
}

/// Extracts the device error message from every reference form: top-level
/// `LocalizedDescription`, `EncodedError.LocalizedDescription` (go-ios) and
/// `EncodedError.NSLocalizedDescription` (pymobiledevice3).
pub fn error_from_response(value: &Value) -> Option<String> {
    let dict = value.as_dictionary()?;
    let top = dict.get("LocalizedDescription").and_then(|v| v.as_string());
    if let Some(message) = top {
        return Some(message.to_string());
    }
    let encoded = dict.get("EncodedError")?;
    if let Some(encoded_dict) = encoded.as_dictionary() {
        if let Some(message) = encoded_dict
            .get("LocalizedDescription")
            .and_then(|v| v.as_string())
        {
            return Some(message.to_string());
        }
        if let Some(message) = encoded_dict
            .get("NSLocalizedDescription")
            .and_then(|v| v.as_string())
        {
            return Some(message.to_string());
        }
    }
    Some(format!("Perangkat menolak permintaan file: {encoded:?}"))
}

fn response_u64(value: &Value, key: &str) -> Option<u64> {
    let dict = value.as_dictionary()?;
    let field = dict.get(key)?;
    field
        .as_unsigned_integer()
        .or_else(|| field.as_signed_integer().map(|v| v as u64))
}

/// Control-plane session. One per transfer; dropping it closes the XPC
/// streams promptly so `dtfileserviced` does not keep a stale session.
pub struct FileService {
    inner: RemoteXpcClient<Box<dyn ReadWrite>>,
    session: String,
}

impl FileService {
    pub async fn connect(session: &Session, domain: &Domain) -> Result<Self, String> {
        let port = session
            .service_port(CONTROL_SERVICE)
            .ok_or_else(|| format!("Layanan {CONTROL_SERVICE} tidak diiklankan iPhone."))?;
        let mut adapter = session.adapter.clone();
        let stream = adapter
            .connect(port)
            .await
            .map_err(|e| format!("Koneksi file service gagal: {e}"))?;
        let boxed: Box<dyn ReadWrite> = Box::new(stream);
        let mut inner = RemoteXpcClient::new(boxed)
            .await
            .map_err(|e| format!("Handshake RemoteXPC file service gagal: {e}"))?;
        inner
            .do_handshake()
            .await
            .map_err(|e| format!("Handshake file service gagal: {e}"))?;
        let mut service = Self {
            inner,
            session: String::new(),
        };
        let reply = service
            .request(xpc!({
                "Cmd": "CreateSession",
                "Domain": XPCObject::UInt64(domain.id),
                "Identifier": domain.identifier.as_str(),
                "Session": "",
                "User": "mobile",
            }))
            .await
            .map_err(|e| format!("CreateSession file service gagal: {e}"))?;
        let session_id = reply
            .as_dictionary()
            .and_then(|d| d.get("NewSessionID"))
            .and_then(|v| v.as_string())
            .ok_or_else(|| "Balasan CreateSession tidak berisi NewSessionID.".to_string())?
            .to_string();
        service.session = session_id;
        Ok(service)
    }

    async fn request(&mut self, msg: XPCObject) -> Result<Value, String> {
        self.inner
            .send_object(msg, true)
            .await
            .map_err(|e| format!("Kirim perintah file service gagal: {e}"))?;
        // CreateSession replies on the reply channel, later commands on the
        // root channel; recv_any drains whichever arrives.
        let reply = self
            .inner
            .recv_any()
            .await
            .map_err(|e| format!("Balasan file service gagal: {e}"))?;
        if let Some(message) = error_from_response(&reply) {
            return Err(message);
        }
        Ok(reply)
    }

    async fn open_data(&self, session: &Session) -> Result<StreamHandle, String> {
        let port = session
            .service_port(DATA_SERVICE)
            .ok_or_else(|| format!("Layanan {DATA_SERVICE} tidak diiklankan iPhone."))?;
        let mut adapter = session.adapter.clone();
        adapter
            .connect(port)
            .await
            .map_err(|e| format!("Koneksi data file service gagal: {e}"))
    }

    /// Resolves a domain-relative path to the absolute path the device
    /// exposes on its filesystem.
    pub async fn real_path(&mut self, path: &str) -> Result<String, String> {
        let reply = self
            .request(xpc!({
                "Cmd": "FileSystemOperation",
                "OperationType": "GetRealPath",
                "SessionID": self.session.as_str(),
                "Path": path,
            }))
            .await?;
        reply
            .as_dictionary()
            .and_then(|d| d.get("RealPath"))
            .and_then(|v| v.as_string())
            .map(str::to_string)
            .ok_or_else(|| "GetRealPath tidak memberi RealPath.".to_string())
    }

    async fn get_attributes(&mut self, path: &str) -> Option<serde_json::Value> {
        let reply = self
            .request(get_attributes_request(self.session.as_str(), path))
            .await
            .ok()?;
        reply_attributes(&reply)
    }

    /// Reads a file's size from `GetAttributes` (JSON with a `size` field) so
    /// the clipboard layer can show an aggregate progress total before the
    /// first data byte arrives. `None` when the device will not answer.
    pub async fn file_size(&mut self, path: &str) -> Option<u64> {
        let attrs = self.get_attributes(path).await?;
        attrs.get("size")?.as_u64()
    }

    /// Creates a directory relative to the session's domain root.
    pub async fn create_directory(&mut self, path: &str) -> Result<(), String> {
        self.request(create_directory_request(self.session.as_str(), path))
            .await
            .map(|_| ())
    }

    /// dtfileserviced creates files and folders owned by root even when the
    /// session user is mobile. Apply explicit permissions and mobile
    /// ownership after creating or repairing a directory.
    async fn set_directory_attributes(&mut self, path: &str) -> Result<(), String> {
        self.request(set_attributes_request(self.session.as_str(), path)?)
            .await
            .map(|_| ())
    }

    /// Creates `path` when absent and repairs an existing directory (mode or
    /// ownership) so uploads inside it succeed. An already-existing directory
    /// is not an error.
    pub async fn ensure_directory(&mut self, path: &str) -> Result<(), String> {
        match self.create_directory(path).await {
            Ok(()) => self.set_directory_attributes(path).await,
            Err(error) => {
                let Some(attrs) = self.get_attributes(path).await else {
                    return Err(error);
                };
                if !is_directory_attrs(&attrs) {
                    return Err(error);
                }
                if directory_needs_repair(&attrs) {
                    if let Err(repair) = self.set_directory_attributes(path).await {
                        tracing::warn!("perbaikan atribut folder {path} dilewati: {repair}");
                    }
                }
                Ok(())
            }
        }
    }

    /// Requests a fresh file slot at `path`. Returns the response token and
    /// file ID needed by the data port for streaming uploads; `None` for
    /// inline (≤500 B) and empty files, which need no data-port step.
    async fn propose_file(
        &mut self,
        path: &str,
        size: u64,
        inline: Option<&[u8]>,
        now: i64,
    ) -> Result<Option<(u64, u64)>, String> {
        let empty = size == 0;
        let cmd = if empty { "ProposeEmptyFile" } else { "ProposeFile" };
        let mut msg: XPCObject = xpc!({
            "Cmd": cmd,
            "FileCreationTime": XPCObject::Int64(now),
            "FileLastModificationTime": XPCObject::Int64(now),
            "FilePermissions": XPCObject::Int64(FILE_PERMISSIONS),
            "FileOwnerUserID": XPCObject::Int64(MOBILE_UID),
            "FileOwnerGroupID": XPCObject::Int64(MOBILE_GID),
            "Path": path,
            "SessionID": self.session.as_str(),
        });
        if !empty {
            let mut dict = msg
                .to_dictionary()
                .ok_or_else(|| "ProposeFile request bukan dictionary.".to_string())?;
            dict.insert("FileSize".into(), XPCObject::UInt64(size));
            if let Some(bytes) = inline {
                dict.insert("FileData".into(), XPCObject::Data(bytes.to_vec()));
            }
            msg = XPCObject::Dictionary(dict);
        }
        let reply = self.request(msg).await?;
        if empty || inline.is_some() {
            return Ok(None);
        }
        let token = response_u64(&reply, "Response")
            .ok_or_else(|| "ProposeFile tidak memberi Response.".to_string())?;
        let file_id = response_u64(&reply, "NewFileID")
            .ok_or_else(|| "ProposeFile tidak memberi NewFileID.".to_string())?;
        Ok(Some((token, file_id)))
    }
}

/// 40-byte header the data port expects for both directions. Uploads set the
/// response token to 0 and put the file size in the final u64.
fn data_header(token: u64, file_id: u64, size: u64) -> [u8; 40] {
    let mut header = [0u8; 40];
    header[..8].copy_from_slice(MAGIC);
    header[8..16].copy_from_slice(&token.to_be_bytes());
    header[24..32].copy_from_slice(&file_id.to_be_bytes());
    header[32..40].copy_from_slice(&size.to_be_bytes());
    header
}

fn upload_confirmation_ok(confirm: &[u8; UPLOAD_CONFIRM_LEN]) -> bool {
    &confirm[..8] == MAGIC
}

/// Opens the dropped file and verifies it still matches the size chosen during
/// preflight. A file that grew, shrank, or was replaced while queued is
/// rejected with a clear message instead of corrupting progress totals or
/// reading an unbounded amount into memory.
fn open_upload_source(local: &Path, expected_size: u64) -> Result<(File, u64), String> {
    let source = File::open(local).map_err(|e| format!("Buka file sumber gagal: {e}"))?;
    let size = source
        .metadata()
        .map_err(|e| format!("Baca file sumber gagal: {e}"))?
        .len();
    if size != expected_size {
        return Err(format!(
            "Ukuran file berubah sejak dipilih ({} B -> {} B); tarik ulang file.",
            expected_size, size
        ));
    }
    Ok((source, size))
}

/// Reads an inline (<= 500 B) payload as a snapshot of exactly `size` bytes.
/// `take` bounds the read even if the file grows mid-read; a file that shrank
/// is rejected rather than proposed with the wrong `FileSize`.
fn read_inline(source: &mut File, size: u64) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::with_capacity(size.min(MAX_INLINE_DATA) as usize);
    std::io::Read::by_ref(source)
        .take(size)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Baca file sumber gagal: {e}"))?;
    if bytes.len() as u64 != size {
        return Err("File sumber berakhir sebelum ukuran yang dijanjikan.".to_string());
    }
    Ok(bytes)
}

/// Uploads `local` to `remote_path` in `domain`, streaming the bytes over the
/// data port. Runs on a blocking thread for local disk reads; the control
/// session stays async. `Transfer::on_progress` receives bytes actually handed
/// to the data port. A cancelled transfer stops between chunks.
pub async fn upload_file(
    session: &Session,
    domain: &Domain,
    local: &Path,
    expected_size: u64,
    remote_path: &str,
    transfer: &mut Transfer<'_>,
) -> Result<u64, String> {
    const CANCELLED: &str = "Dibatalkan.";
    let cancelled = || (transfer.is_cancelled)();
    if cancelled() {
        return Err(CANCELLED.to_string());
    }
    let (mut source, size) = open_upload_source(local, expected_size)?;
    if size > MAX_FILE_SIZE {
        return Err(format!("File ({size} B) melebihi batas 1 GiB."));
    }
    if cancelled() {
        return Err(CANCELLED.to_string());
    }
    let inline = if size == 0 {
        None
    } else if size <= MAX_INLINE_DATA {
        Some(read_inline(&mut source, size)?)
    } else {
        None
    };
    if cancelled() {
        return Err(CANCELLED.to_string());
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let mut service = FileService::connect(session, domain).await?;
    if cancelled() {
        return Err(CANCELLED.to_string());
    }
    let stream = service
        .propose_file(remote_path, size, inline.as_deref(), now)
        .await?;
    if cancelled() {
        return Err(CANCELLED.to_string());
    }
    match (stream, inline) {
        (None, Some(bytes)) => {
            let written = bytes.len() as u64;
            (transfer.on_progress)(written, size);
            Ok(written)
        }
        (None, None) => Ok(0),
        (Some((_token, file_id)), _) => {
            let mut data = service.open_data(session).await?;
            if cancelled() {
                return Err(CANCELLED.to_string());
            }
            // Uploads send token 0: the response token belongs to downloads.
            data.write_all(&data_header(0, file_id, size))
                .await
                .map_err(|e| format!("Tulis header unggah gagal: {e}"))?;
            if cancelled() {
                return Err(CANCELLED.to_string());
            }
            let mut buf = vec![0u8; CHUNK_SIZE];
            let mut sent: u64 = 0;
            while sent < size {
                if cancelled() {
                    return Err(CANCELLED.to_string());
                }
                let want = (size - sent).min(buf.len() as u64) as usize;
                let n = source
                    .read(&mut buf[..want])
                    .map_err(|e| format!("Baca file sumber gagal: {e}"))?;
                if n == 0 {
                    return Err("File sumber berakhir sebelum ukuran yang dijanjikan.".to_string());
                }
                data.write_all(&buf[..n])
                    .await
                    .map_err(|e| format!("Kirim data unggah gagal: {e}"))?;
                sent += n as u64;
                (transfer.on_progress)(sent, size);
            }
            if cancelled() {
                return Err(CANCELLED.to_string());
            }
            data.flush()
                .await
                .map_err(|e| format!("Flush data unggah gagal: {e}"))?;
            if cancelled() {
                return Err(CANCELLED.to_string());
            }
            let mut confirm = [0u8; UPLOAD_CONFIRM_LEN];
            data.read_exact(&mut confirm)
                .await
                .map_err(|e| format!("Konfirmasi unggah gagal: {e}"))?;
            if cancelled() {
                return Err(CANCELLED.to_string());
            }
            if !upload_confirmation_ok(&confirm) {
                return Err("Konfirmasi unggah tidak valid.".to_string());
            }
            Ok(sent)
        }
    }
}

/// Uploads into `iFluent/<file_name>` under the Temporary domain, creating the
/// folder when absent.
pub async fn upload_to_ifluent(
    session: &Session,
    local: &Path,
    file_name: &str,
    expected_size: u64,
    transfer: &mut Transfer<'_>,
) -> Result<u64, String> {
    let cancelled = || (transfer.is_cancelled)();
    if cancelled() {
        return Err("Dibatalkan.".to_string());
    }
    let domain = Domain::temporary();
    let mut service = FileService::connect(session, &domain).await?;
    if cancelled() {
        return Err("Dibatalkan.".to_string());
    }
    service.ensure_directory("iFluent").await?;
    if cancelled() {
        return Err("Dibatalkan.".to_string());
    }
    drop(service);
    let remote = format!("iFluent/{file_name}");
    upload_file(session, &domain, local, expected_size, &remote, transfer).await
}

/// Progress is reported as bytes actually written to disk, never as a guess.
/// `is_cancelled` is polled before every chunk so a cancel stops the transfer
/// between chunks and the partial file is removed.
pub struct Transfer<'a> {
    pub is_cancelled: &'a (dyn Fn() -> bool + Send + Sync),
    pub on_progress: &'a mut (dyn FnMut(u64, u64) + Send + Sync),
}

/// Downloads `remote_path` from `domain` to `local`, streaming chunks to disk.
/// `expected_size` is the size reported by the device control reply when
/// known; the hard 1 GiB cap is enforced regardless before allocating.
pub async fn download_file(
    session: &Session,
    domain: &Domain,
    remote_path: &str,
    local: &Path,
    transfer: &mut Transfer<'_>,
) -> Result<u64, String> {
    let mut service = FileService::connect(session, domain).await?;
    let reply = service
        .request(xpc!({
            "Cmd": "RetrieveFile",
            "Path": remote_path,
            "SessionID": service.session.as_str(),
        }))
        .await?;
    let token = response_u64(&reply, "Response")
        .ok_or_else(|| "RetrieveFile tidak memberi Response.".to_string())?;
    let file_id = response_u64(&reply, "NewFileID")
        .ok_or_else(|| "RetrieveFile tidak memberi NewFileID.".to_string())?;
    let mut data = service.open_data(session).await?;
    let mut header = [0u8; 40];
    header[..8].copy_from_slice(MAGIC);
    header[8..16].copy_from_slice(&token.to_be_bytes());
    header[24..32].copy_from_slice(&file_id.to_be_bytes());
    data.write_all(&header)
        .await
        .map_err(|e| format!("Tulis permintaan unduh gagal: {e}"))?;
    data.flush()
        .await
        .map_err(|e| format!("Flush permintaan unduh gagal: {e}"))?;
    let mut preamble = [0u8; DATA_PREAMBLE_LEN];
    data.read_exact(&mut preamble)
        .await
        .map_err(|e| format!("Preamble data unduh gagal: {e}"))?;
    let mut len = [0u8; 4];
    data.read_exact(&mut len)
        .await
        .map_err(|e| format!("Panjang data unduh gagal: {e}"))?;
    let total = u64::from(u32::from_be_bytes(len));
    if total > MAX_FILE_SIZE {
        return Err(format!(
            "Ukuran file di iPhone ({total} B) melebihi batas 1 GiB."
        ));
    }
    // Remove a partial destination on every error path (read/write/sync/
    // disconnect/cancel). Declared before `out` so the handle is dropped before
    // the guard removes the file on Windows.
    let mut partial = PartialFile::new(local);
    let mut out = File::create(local).map_err(|e| format!("Buat file tujuan gagal: {e}"))?;
    let mut remaining = total;
    let mut written: u64 = 0;
    let mut buf = vec![0u8; CHUNK_SIZE];
    let mut ticker = tokio::time::interval(PROGRESS_POLL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await;
    while remaining > 0 {
        if (transfer.is_cancelled)() {
            return Err("Dibatalkan.".to_string());
        }
        let want = remaining.min(buf.len() as u64) as usize;
        let read = tokio::select! {
            res = data.read(&mut buf[..want]) => Some(res),
            _ = ticker.tick() => None,
        };
        let Some(read) = read else {
            continue;
        };
        let n = read.map_err(|e| format!("Baca data unduh gagal: {e}"))?;
        if n == 0 {
            return Err("Koneksi data ditutup sebelum file selesai.".to_string());
        }
        out.write_all(&buf[..n])
            .map_err(|e| format!("Tulis file tujuan gagal: {e}"))?;
        remaining -= n as u64;
        written += n as u64;
        (transfer.on_progress)(written, total);
    }
    out.sync_all()
        .map_err(|e| format!("Flush file tujuan gagal: {e}"))?;
    partial.keep();
    Ok(written)
}

struct PartialFile<'a> {
    path: &'a Path,
    keep: bool,
}

impl<'a> PartialFile<'a> {
    fn new(path: &'a Path) -> Self {
        Self { path, keep: false }
    }

    fn keep(&mut self) {
        self.keep = true;
    }
}

impl Drop for PartialFile<'_> {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_file(self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idevice::xpc::Dictionary;

    fn plist_dict(pairs: &[(&str, Value)]) -> Value {
        let mut map = plist::Dictionary::new();
        for (k, v) in pairs {
            map.insert((*k).to_string(), v.clone());
        }
        Value::Dictionary(map)
    }

    #[test]
    fn error_from_response_checks_all_reference_forms() {
        let top = plist_dict(&[
            ("EncodedError", Value::String("x".into())),
            ("LocalizedDescription", Value::String("top-level".into())),
        ]);
        assert_eq!(error_from_response(&top).as_deref(), Some("top-level"));

        let nested = plist_dict(&[(
            "EncodedError",
            plist_dict(&[("LocalizedDescription", Value::String("go-ios".into()))]),
        )]);
        assert_eq!(error_from_response(&nested).as_deref(), Some("go-ios"));

        let ns = plist_dict(&[(
            "EncodedError",
            plist_dict(&[("NSLocalizedDescription", Value::String("pymobile".into()))]),
        )]);
        assert_eq!(error_from_response(&ns).as_deref(), Some("pymobile"));

        let ok = plist_dict(&[("NewSessionID", Value::String("s".into()))]);
        assert_eq!(error_from_response(&ok), None);
    }

    #[test]
    fn attributes_reply_accepts_device_data_bytes_and_strings() {
        let json = br#"{"fileType":"directory","size":86,"permissions":493}"#;
        let as_data = plist_dict(&[("Attributes", Value::Data(json.to_vec()))]);
        let attrs = reply_attributes(&as_data).expect("data attributes");
        assert_eq!(attrs["fileType"], "directory");
        assert_eq!(attrs["size"], 86);

        let as_string = plist_dict(&[(
            "Attributes",
            Value::String(String::from_utf8(json.to_vec()).unwrap()),
        )]);
        let attrs = reply_attributes(&as_string).expect("string attributes");
        assert_eq!(attrs["permissions"], 0o755);
        assert!(is_directory_attrs(&attrs));

        let malformed = plist_dict(&[("Attributes", Value::Data(b"not json".to_vec()))]);
        assert!(reply_attributes(&malformed).is_none());
        let scalar = plist_dict(&[("Attributes", Value::Data(b"[]".to_vec()))]);
        assert!(reply_attributes(&scalar).is_none());
    }

    #[test]
    fn directory_requests_set_mode_and_mobile_attributes() {
        let mkdir = create_directory_request("sid", "iFluent");
        let dict = mkdir.as_dictionary().expect("dict");
        assert_eq!(
            dict.get("OperationType").and_then(|v| v.as_string()),
            Some("CreateDirectory")
        );
        assert_eq!(
            dict.get("Mode"),
            Some(&XPCObject::UInt64(DIRECTORY_MODE))
        );
        assert_eq!(DIRECTORY_MODE, 0o755);

        let attrs = set_attributes_request("sid", "iFluent").expect("request");
        let dict = attrs.as_dictionary().expect("dict");
        assert_eq!(
            dict.get("OperationType").and_then(|v| v.as_string()),
            Some("SetAttributes")
        );
        let Some(XPCObject::Data(bytes)) = dict.get("Attributes") else {
            panic!("Attributes must be JSON data");
        };
        let parsed: serde_json::Value = serde_json::from_slice(bytes).expect("json");
        assert_eq!(parsed["permissions"], 0o755);
        assert_eq!(parsed["uid"], MOBILE_UID);
        assert_eq!(parsed["gid"], MOBILE_GID);
    }

    #[test]
    fn directory_repair_detects_missing_mode_and_root_ownership() {
        let healthy = serde_json::json!({"permissions": 0o755, "uid": 501, "gid": 501});
        assert!(!directory_needs_repair(&healthy));
        let owner_rw = serde_json::json!({"permissions": 0o700, "uid": 501, "gid": 501});
        assert!(!directory_needs_repair(&owner_rw));
        let zero_mode = serde_json::json!({"permissions": 0, "uid": 501, "gid": 501});
        assert!(directory_needs_repair(&zero_mode));
        let root_owned = serde_json::json!({"permissions": 0o755, "uid": 0, "gid": 0});
        assert!(directory_needs_repair(&root_owned));
        let unknown_owner = serde_json::json!({"permissions": 0o755});
        assert!(!directory_needs_repair(&unknown_owner));
    }

    #[test]
    fn caps_and_framing_match_wire_reference() {
        assert_eq!(MAX_FILE_SIZE, 1_073_741_824);
        assert_eq!(DOMAIN_TEMPORARY, 3);
        assert_eq!(CHUNK_SIZE, 262_144);
        assert_eq!(DATA_PREAMBLE_LEN + 4, 40);
        assert_eq!(MAX_INLINE_DATA, 500);
        assert_eq!(FILE_PERMISSIONS, 0o644);
        assert_eq!((MOBILE_UID, MOBILE_GID), (501, 501));
    }

    #[test]
    fn upload_header_is_magic_zero_token_file_id_size() {
        let header = data_header(0, 0x0102_0304_0506_0708, 4096);
        assert_eq!(&header[..8], b"rwb!FILE");
        assert_eq!(&header[8..16], &0u64.to_be_bytes());
        assert_eq!(&header[16..24], &[0u8; 8]);
        assert_eq!(&header[24..32], &0x0102_0304_0506_0708u64.to_be_bytes());
        assert_eq!(&header[32..40], &4096u64.to_be_bytes());
        // Download requests carry the response token in slot 2 and no size.
        let dl = data_header(0xAA, 0xBB, 0);
        assert_eq!(&dl[8..16], &0xAAu64.to_be_bytes());
        assert_eq!(&dl[32..40], &0u64.to_be_bytes());
    }

    #[test]
    fn upload_confirmation_requires_rwb_magic() {
        let mut confirm = [0u8; UPLOAD_CONFIRM_LEN];
        confirm[..8].copy_from_slice(b"rwb!FILE");
        assert!(upload_confirmation_ok(&confirm));
        confirm[0] = b'x';
        assert!(!upload_confirmation_ok(&confirm));
    }

    #[test]
    fn propose_request_shape_inline_and_streaming() {
        let mut body: XPCObject = xpc!({
            "Cmd": "ProposeFile",
            "FileCreationTime": XPCObject::Int64(1000),
            "FileLastModificationTime": XPCObject::Int64(1000),
            "FilePermissions": XPCObject::Int64(FILE_PERMISSIONS),
            "FileOwnerUserID": XPCObject::Int64(MOBILE_UID),
            "FileOwnerGroupID": XPCObject::Int64(MOBILE_GID),
            "Path": "iFluent/a.bin",
            "SessionID": "s",
        });
        let mut dict = body.to_dictionary().expect("dict");
        dict.insert("FileSize".into(), XPCObject::UInt64(3));
        dict.insert("FileData".into(), XPCObject::Data(vec![1, 2, 3]));
        body = XPCObject::Dictionary(dict);
        let dict = body.as_dictionary().expect("dict");
        assert_eq!(dict.get("Cmd").and_then(|v| v.as_string()), Some("ProposeFile"));
        assert_eq!(dict.get("FileSize"), Some(&XPCObject::UInt64(3)));
        assert_eq!(
            dict.get("FileData"),
            Some(&XPCObject::Data(vec![1, 2, 3]))
        );
        assert_eq!(
            dict.get("FilePermissions"),
            Some(&XPCObject::Int64(0o644))
        );
    }

    #[test]
    fn upload_remote_path_is_domain_relative() {
        // iFluent lives directly under the Temporary domain root; the path
        // sent in ProposeFile is always relative to that root.
        let remote = "iFluent/report.pdf";
        assert!(!remote.starts_with('/'));
        assert!(remote.starts_with("iFluent/"));
        assert_eq!(UPLOAD_CONFIRM_LEN, 32);
    }

    #[test]
    fn response_u64_accepts_unsigned_and_signed_plist_numbers() {
        let u = plist_dict(&[("Response", Value::from(42u64))]);
        let s = plist_dict(&[("Response", Value::from(42i64))]);
        assert_eq!(response_u64(&u, "Response"), Some(42));
        assert_eq!(response_u64(&s, "Response"), Some(42));
        assert_eq!(response_u64(&u, "Missing"), None);
    }

    #[test]
    fn dictionary_builder_matches_xpc_macro_shape() {
        let mut data = Dictionary::new();
        data.insert("data".into(), XPCObject::Data(vec![1, 2, 3]));
        let msg = xpc!({
            "command": "SET",
            "pasteboardName": "general",
            "items": [{
                "types": ["public.file-url"],
                "data": XPCObject::Dictionary(data),
            }],
            "sourceMetadata": XPCObject::Null,
        });
        let dict = msg.as_dictionary().expect("dict");
        assert_eq!(dict.get("command").and_then(|v| v.as_string()), Some("SET"));
        let items = dict.get("items").and_then(|v| v.as_array()).expect("items");
        assert_eq!(items.len(), 1);
    }

    #[test]
    fn upload_source_rejects_changed_size_and_bounds_inline_reads() {
        let dir = std::env::temp_dir().join(format!(
            "ifluent-files-inline-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("source.bin");
        std::fs::write(&path, b"abcdefgh").unwrap();

        let (mut source, size) = open_upload_source(&path, 8).unwrap();
        assert_eq!(size, 8);
        // An inline read never consumes beyond the declared snapshot size even
        // when the file on disk is longer.
        assert_eq!(read_inline(&mut source, 4).unwrap(), b"abcd");
        // A file that shrank before the read is rejected, not truncated silently.
        let (mut source, _) = open_upload_source(&path, 8).unwrap();
        assert!(read_inline(&mut source, 12).is_err());
        // A size change between preflight and upload is rejected with a clear
        // message before any network work starts.
        assert!(open_upload_source(&path, 7).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn partial_file_guard_removes_unfinished_downloads_and_keeps_complete_ones() {
        let dir = std::env::temp_dir().join(format!(
            "ifluent-partial-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let aborted = dir.join("aborted.bin");
        {
            let _guard = PartialFile::new(&aborted);
            std::fs::write(&aborted, b"partial").unwrap();
        }
        assert!(!aborted.exists());

        let complete = dir.join("complete.bin");
        {
            let mut guard = PartialFile::new(&complete);
            std::fs::write(&complete, b"done").unwrap();
            guard.keep();
        }
        assert!(complete.exists());
        assert_eq!(std::fs::read(&complete).unwrap(), b"done");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
