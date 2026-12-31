//! Streaming download over the CoreDevice file service.
//!
//! Wire format from pymobiledevice3 `remote/core_device/file_service.py` and
//! go-ios `ios/fileservice/{fileservice.go,datatransfer.go}`:
//! - control: RemoteXPC on `com.apple.coredevice.fileservice.control`, one
//!   `CreateSession` per domain, then `RetrieveFile` / `FileSystemOperation`;
//! - data: raw TCP on `com.apple.coredevice.fileservice.data`, a 40-byte
//!   `rwb!FILE` header, then a 36-byte preamble plus a big-endian u32 length
//!   plus the bytes.
//!
//! Files stream to local disk in 256 KiB chunks, the 1 GiB cap is enforced
//! before allocating or writing, and a cancel flag is polled between chunks.

use std::fs::File;
use std::io::Write;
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

    /// Reads a file's size from `GetAttributes` (JSON with a `size` field) so
    /// the clipboard layer can show an aggregate progress total before the
    /// first data byte arrives. `None` when the device will not answer.
    pub async fn file_size(&mut self, path: &str) -> Option<u64> {
        let reply = self
            .request(xpc!({
                "Cmd": "FileSystemOperation",
                "OperationType": "GetAttributes",
                "SessionID": self.session.as_str(),
                "Path": path,
                "FollowSymlinks": true,
            }))
            .await
            .ok()?;
        let raw = reply
            .as_dictionary()?
            .get("Attributes")?
            .as_string()?;
        let json: serde_json::Value = serde_json::from_str(raw).ok()?;
        json.get("size")?.as_u64()
    }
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
    let mut out = File::create(local).map_err(|e| format!("Buat file tujuan gagal: {e}"))?;
    let mut remaining = total;
    let mut written: u64 = 0;
    let mut buf = vec![0u8; CHUNK_SIZE];
    let mut ticker = tokio::time::interval(PROGRESS_POLL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await;
    while remaining > 0 {
        if (transfer.is_cancelled)() {
            drop(data);
            drop(out);
            let _ = std::fs::remove_file(local);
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
            drop(out);
            let _ = std::fs::remove_file(local);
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
    Ok(written)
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
    fn caps_and_framing_match_wire_reference() {
        assert_eq!(MAX_FILE_SIZE, 1_073_741_824);
        assert_eq!(DOMAIN_TEMPORARY, 3);
        assert_eq!(CHUNK_SIZE, 262_144);
        assert_eq!(DATA_PREAMBLE_LEN + 4, 40);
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
}
