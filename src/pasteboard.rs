//! iPhone general-pasteboard promise protocol.
//!
//! Wire facts follow CopiaGo `crates/copiago-device/src/pasteboard/`
//! (message shapes and constants, implementation independent):
//! - every `PULL` opens its own RemoteXPC connection and sends a `dataPolicy`
//!   (`allPromised`, `promiseSecondary`, `allResolved` or `thresholdData`);
//! - replies are 24-byte wrapper-framed XPC messages carried on HTTP/2 stream 3
//!   after the root stream 1 handshake;
//! - a file payload is streamed out of the first dictionary entry for the
//!   chosen UTI (no whole-payload buffering) and the reply's metadata change ID
//!   is checked against the offer before the bytes are accepted;
//! - a pasteboard carrying Universal Clipboard content is refused with error
//!   26006 until the phone copies anew.

use std::fmt;
use std::io::{Cursor, Write};
use std::time::Duration;

use idevice::xpc::{Dictionary, XPCObject};
use idevice::RemoteXpcClient;
use plist::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::{timeout, Instant};

use crate::files::MAX_FILE_SIZE;

pub const GENERAL_PASTEBOARD: &str = "general";
pub const FILE_DESCRIPTOR: &str = "com.apple.DocumentManager.FPItem.File";
pub const FINODE_DESCRIPTOR: &str = "com.apple.DocumentManager.FINode.File";
const PHOTO_IDENTIFIER: &str = "com.apple.mobileslideshow.asset.localidentifier";
pub const UTI_FILE_URL: &str = "public.file-url";
pub const UTI_URL: &str = "public.url";
pub const INLINE_TEXT: [&str; 3] = [
    "public.utf8-plain-text",
    "public.plain-text",
    "public.text",
];
// These justify a content request but are not themselves UTF-8 text.
const DECLARED_TEXT: [&str; 3] = [
    "public.utf16-plain-text",
    "public.utf16-external-plain-text",
    "public.url",
];
const WEB_ARCHIVE: &str = "com.apple.webarchive";
pub const PNG_UTI: &str = "public.png";
pub const JPEG_UTI: &str = "public.jpeg";
pub const HEIC_UTI: &str = "public.heic";
// Order is the image preference for items carrying several raster UTIs
// (CopiaGo `pasteboard/content.rs` IMAGE_FORMATS).
const IMAGE_FORMATS: [(&str, &str); 6] = [
    (PNG_UTI, "image/png"),
    (JPEG_UTI, "image/jpeg"),
    (HEIC_UTI, "image/heic"),
    ("public.tiff", "image/tiff"),
    ("com.compuserve.gif", "image/gif"),
    ("org.webmproject.webp", "image/webp"),
];
/// Bound on a transcoded HEIC alternate (CopiaGo `MAX_ALTERNATE_IMAGE_BYTES`).
pub const MAX_ALTERNATE_IMAGE_BYTES: usize = 64 * 1024 * 1024;

/// Movie UTIs a Photos video copy can carry, with the file extension used when
/// the pasteboard returns the bytes inline. Order is the preference within an
/// item (CopiaGo treats all of these as unsupported video; see AUDIT.md).
pub const VIDEO_FORMATS: [(&str, &str); 6] = [
    ("public.mpeg-4", "mp4"),
    ("com.apple.quicktime-movie", "mov"),
    ("com.apple.m4v-video", "m4v"),
    ("public.avi", "avi"),
    ("public.mpeg", "mpg"),
    ("public.mpeg-2-video", "mpg"),
];

pub const MIB: u64 = 1024 * 1024;
/// `allPromised` / `thresholdData` replies carry metadata only.
pub const MAX_METADATA_BODY: u64 = 2 * MIB;
/// `promiseSecondary` / `allResolved` replies may inline one representation.
pub const MAX_CONTENT_BODY: u64 = 66 * MIB;
/// File description pull threshold (bounded metadata).
pub const DESCRIPTION_BYTES: i64 = 256 * 1024;
pub const MAX_TEXT_BYTES: u64 = 64 * MIB;
pub const MAX_RETRY_BYTES: u64 = MIB;

const REMOTE_CLIPBOARD_DOMAIN: &str = "com.apple.dt.CoreDeviceError";
const REMOTE_CLIPBOARD_CODE: i64 = 26006;

const MAX_KEY_BYTES: usize = 1024;
const XPC_HEADER: [u8; 8] = [0x42, 0x37, 0x13, 0x42, 5, 0, 0, 0];
const NULL: u32 = 0x1000;
const BOOL: u32 = 0x2000;
const INT64: u32 = 0x3000;
const UINT64: u32 = 0x4000;
const DOUBLE: u32 = 0x5000;
const DATE: u32 = 0x7000;
const DATA: u32 = 0x8000;
const STRING: u32 = 0x9000;
const UUID: u32 = 0xa000;
const ARRAY: u32 = 0xe000;
const DICTIONARY: u32 = 0xf000;
const FILE_TRANSFER: u32 = 0x1a000;

const ROOT: u32 = 1;
const REPLY: u32 = 3;
const FRAME_BYTES: usize = 16 * 1024;
const WRAPPER_MAGIC: u32 = 0x29b00b92;
const WINDOW_BATCH: u32 = 64 * 1024;
const END_STREAM: u8 = 1;
const PADDED: u8 = 8;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(200);

/// Pasteboard pull policy and its bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PullPolicy {
    AllPromised,
    PromiseSecondary,
    AllResolved,
    Threshold(i64),
}

impl PullPolicy {
    pub fn timeout(self) -> Duration {
        match self {
            Self::AllPromised => Duration::from_secs(8),
            Self::PromiseSecondary => Duration::from_secs(15),
            Self::Threshold(_) | Self::AllResolved => Duration::from_secs(30),
        }
    }

    pub fn max_body(self) -> u64 {
        match self {
            Self::AllPromised | Self::Threshold(_) => MAX_METADATA_BODY,
            Self::PromiseSecondary | Self::AllResolved => MAX_CONTENT_BODY,
        }
    }
}

/// Identifies the phone pasteboard state an offer was created from.
/// `nonce` keeps the binary-plist encoding of the device value so text and
/// binary nonces of equal-looking content stay distinct.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PasteboardChange {
    pub nonce: Option<Vec<u8>>,
    pub count: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasteError {
    Disconnected,
    Request,
    TimedOut,
    OfferExpired,
    DataUnavailable,
    UnsupportedPayload,
    TooLarge,
    SizeMismatch,
    Truncated,
    InvalidReply,
    Destination,
    Cancelled,
}

impl PasteError {
    /// Timeouts and transport failures leave the pasteboard state unknown, so
    /// the caller must retry instead of marking the listing as consumed.
    pub fn is_transient(self) -> bool {
        matches!(
            self,
            Self::Disconnected | Self::Request | Self::TimedOut | Self::Truncated
        )
    }
}

impl fmt::Display for PasteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Disconnected => "iPhone is not connected",
            Self::Request => "pasteboard request failed",
            Self::TimedOut => "pasteboard request timed out",
            Self::OfferExpired => "pasteboard changed since the file was offered",
            Self::DataUnavailable => "file data was not supplied inline",
            Self::UnsupportedPayload => "pasteboard returned a separate file stream descriptor",
            Self::TooLarge => "file or file reply exceeds the transfer limit",
            Self::SizeMismatch => "file byte count differs from the offer",
            Self::Truncated => "connection ended before the complete reply",
            Self::InvalidReply => "invalid pasteboard reply",
            Self::Destination => "could not write the file data",
            Self::Cancelled => "transfer cancelled",
        })
    }
}

impl std::error::Error for PasteError {}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub change: Option<PasteboardChange>,
    items: Vec<Item>,
    /// The phone refused the request because the pasteboard holds Universal
    /// Clipboard content from another Apple device.
    pub remote: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Item {
    index: usize,
    types: Vec<String>,
    entries: plist::Dictionary,
}

impl Item {
    pub fn declares(&self, uti: &str) -> bool {
        self.types.iter().any(|ty| ty == uti)
    }

    pub fn take_entry(&mut self, uti: &str) -> Option<plist::Dictionary> {
        self.entries.remove(uti)?.into_dictionary()
    }

    fn take_inline(&mut self, uti: &str) -> Option<Value> {
        self.take_entry(uti)?.remove("data")
    }

    fn entry(&self, uti: &str) -> Option<&plist::Dictionary> {
        self.entries.get(uti)?.as_dictionary()
    }

    /// A HEIC photo can be transcoded on request to JPEG or PNG, as long as
    /// the item declares that representation and its size stays bounded.
    pub fn permits_alternate(&self, uti: &str) -> bool {
        self.declares(uti)
            && self
                .entry(uti)
                .and_then(|entry| entry.get("size"))
                .and_then(Value::as_unsigned_integer)
                .is_none_or(|size| size <= MAX_ALTERNATE_IMAGE_BYTES as u64)
    }
}

impl Snapshot {
    pub fn remote() -> Self {
        Self {
            remote: true,
            ..Self::default()
        }
    }

    pub fn from_reply(reply: Value) -> Option<Self> {
        let mut reply = reply.into_dictionary()?;
        let Some(mut board) = reply.remove("pasteboard").and_then(Value::into_dictionary) else {
            return Some(Self::default());
        };
        let change = change_id(&board);
        let items = board
            .remove("items")
            .and_then(Value::into_array)
            .unwrap_or_default()
            .into_iter()
            .enumerate()
            .map(|(index, value)| {
                // Keep the wire position for comparisons across PULL replies.
                let mut item = value.into_dictionary().unwrap_or_default();
                Item {
                    index,
                    types: item
                        .remove("types")
                        .and_then(Value::into_array)
                        .unwrap_or_default()
                        .into_iter()
                        .filter_map(Value::into_string)
                        .collect(),
                    entries: item
                        .remove("data")
                        .and_then(Value::into_dictionary)
                        .unwrap_or_default(),
                }
            })
            .collect();
        Some(Self {
            change,
            items,
            remote: false,
        })
    }

    pub fn types(&self) -> impl Iterator<Item = &str> {
        self.items
            .iter()
            .flat_map(|item| item.types.iter().map(String::as_str))
    }

    pub fn item_count(&self) -> usize {
        self.items.len()
    }

    pub fn has_different_change(&self, other: &Self) -> bool {
        matches!(
            (&self.change, &other.change),
            (Some(left), Some(right)) if left != right
        )
    }

    /// Same change ID and same item type lists, in wire order.
    pub fn matches_listing(&self, listing: &Self) -> bool {
        self.change == listing.change
            && self.items.len() == listing.items.len()
            && self
                .items
                .iter()
                .zip(&listing.items)
                .all(|(a, b)| a.types == b.types)
    }

    pub fn declares_image(&self) -> bool {
        self.types()
            .any(|name| IMAGE_FORMATS.iter().any(|(uti, _)| *uti == name))
    }

    pub fn declares_text(&self) -> bool {
        self.types()
            .any(|name| INLINE_TEXT.contains(&name) || DECLARED_TEXT.contains(&name))
    }

    pub fn declares_video(&self) -> bool {
        self.types()
            .any(|name| VIDEO_FORMATS.iter().any(|(uti, _)| *uti == name))
    }

    /// A web link may carry plain text, whereas a file URL points at a file.
    pub fn declares_file(&self) -> bool {
        self.types().any(|t| is_file_like(t) && t != UTI_URL) || file_content_type(self).is_some()
    }

    pub fn declares_file_url(&self) -> bool {
        self.types().any(|t| t == UTI_FILE_URL)
    }

    pub fn item_mut(&mut self, index: usize) -> Option<&mut Item> {
        self.items.iter_mut().find(|item| item.index == index)
    }

    pub fn item(&self, index: usize) -> Option<&Item> {
        self.items.iter().find(|item| item.index == index)
    }

    /// Takes the first inline raster image, preferring the IMAGE_FORMATS order
    /// within each item, then falling back to an image embedded in a
    /// `com.apple.webarchive` (CopiaGo `Snapshot::take_image`).
    pub fn take_image(&mut self) -> Option<(usize, String, Vec<u8>)> {
        for item in &mut self.items {
            for &(uti, _) in &IMAGE_FORMATS {
                let Some(bytes) = item.take_inline(uti).and_then(|value| value.into_data()) else {
                    continue;
                };
                if !bytes.is_empty() {
                    return Some((item.index, uti.to_owned(), bytes));
                }
            }
        }
        for item in &mut self.items {
            let Some(archive) = item.take_inline(WEB_ARCHIVE).and_then(|value| value.into_data()) else {
                continue;
            };
            if let Some((uti, bytes)) = webarchive_image(&archive) {
                return Some((item.index, uti, bytes));
            }
        }
        None
    }

    /// Takes the first inline movie representation in `VIDEO_FORMATS` order.
    pub fn take_video(&mut self) -> Option<(usize, String, Vec<u8>)> {
        for item in &mut self.items {
            for &(uti, _) in &VIDEO_FORMATS {
                let Some(bytes) = item.take_inline(uti).and_then(|value| value.into_data()) else {
                    continue;
                };
                if !bytes.is_empty() {
                    return Some((item.index, uti.to_owned(), bytes));
                }
            }
        }
        None
    }

    /// One-line diagnostic of the declared types and entry metadata, never
    /// payload bytes. Used to identify which shape a copy put on the wire.
    pub fn describe_listing(&self) -> String {
        let mut out = format!(
            "remote={} change={:?} items={}",
            self.remote,
            self.change.as_ref().map(|change| change.count),
            self.items.len()
        );
        for item in &self.items {
            out.push_str(&format!(" | #{} types=[{}]", item.index, item.types.join(",")));
            for (uti, value) in &item.entries {
                let Some(entry) = value.as_dictionary() else {
                    continue;
                };
                let data = match entry.get("data") {
                    Some(Value::Data(bytes)) => format!("inline:{}", bytes.len()),
                    None => "none".to_owned(),
                    Some(_) => "other".to_owned(),
                };
                let promised = entry.get("isPromised").and_then(Value::as_boolean);
                let size = entry.get("size").and_then(Value::as_unsigned_integer);
                out.push_str(&format!(" {uti}({data},promised={promised:?},size={size:?})"));
            }
        }
        out
    }

    pub fn take_entry(&mut self, uti: &str) -> Option<plist::Dictionary> {
        self.items.iter_mut().find_map(|item| item.take_entry(uti))
    }

    pub fn take_text(&mut self) -> Option<String> {
        self.items.iter_mut().find_map(|item| {
            INLINE_TEXT
                .into_iter()
                .find_map(|uti| item.take_inline(uti).and_then(|v| decode_text(&v)))
        })
    }

    /// Inline `public.file-url` values from every item of this snapshot.
    pub fn inline_file_urls(&self) -> Vec<String> {
        let mut urls = Vec::new();
        for item in &self.items {
            let Some(uri) = inline_file_url(item) else {
                continue;
            };
            urls.push(uri);
        }
        urls
    }

    /// Deterministic digest of the item list (wire position, declared types and
    /// entries) used as the change key when the phone omits a change ID.
    pub fn signature(&self) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update((self.items.len() as u64).to_le_bytes());
        for item in &self.items {
            hasher.update((item.index as u64).to_le_bytes());
            hasher.update((item.types.len() as u64).to_le_bytes());
            for uti in &item.types {
                hasher.update((uti.len() as u64).to_le_bytes());
                hasher.update(uti.as_bytes());
            }
            hasher.update((item.entries.len() as u64).to_le_bytes());
            let mut keys: Vec<&String> = item.entries.keys().collect();
            keys.sort();
            for key in keys {
                hasher.update((key.len() as u64).to_le_bytes());
                hasher.update(key.as_bytes());
                hash_value(&mut hasher, &item.entries[key]);
            }
        }
        hasher.finalize().into()
    }
}

fn hash_value(hasher: &mut Sha256, value: &Value) {
    match value {
        Value::Array(values) => {
            hasher.update([0u8]);
            hasher.update((values.len() as u64).to_le_bytes());
            for value in values {
                hash_value(hasher, value);
            }
        }
        Value::Dictionary(entries) => {
            hasher.update([1u8]);
            hasher.update((entries.len() as u64).to_le_bytes());
            let mut keys: Vec<&String> = entries.keys().collect();
            keys.sort();
            for key in keys {
                hasher.update((key.len() as u64).to_le_bytes());
                hasher.update(key.as_bytes());
                hash_value(hasher, &entries[key]);
            }
        }
        Value::Boolean(flag) => {
            hasher.update([2u8, u8::from(*flag)]);
        }
        Value::Data(bytes) => {
            hasher.update([3u8]);
            hasher.update((bytes.len() as u64).to_le_bytes());
            hasher.update(bytes);
        }
        Value::Date(date) => {
            hasher.update([4u8]);
            let text = date.to_xml_format();
            hasher.update((text.len() as u64).to_le_bytes());
            hasher.update(text.as_bytes());
        }
        Value::Real(real) => {
            hasher.update([5u8]);
            hasher.update(real.to_bits().to_le_bytes());
        }
        Value::Integer(integer) => {
            if let Some(signed) = integer.as_signed() {
                hasher.update([6u8]);
                hasher.update(signed.to_le_bytes());
            } else if let Some(unsigned) = integer.as_unsigned() {
                hasher.update([7u8]);
                hasher.update(unsigned.to_le_bytes());
            }
        }
        Value::String(text) => {
            hasher.update([8u8]);
            hasher.update((text.len() as u64).to_le_bytes());
            hasher.update(text.as_bytes());
        }
        Value::Uid(uid) => {
            hasher.update([9u8]);
            hasher.update(uid.get().to_le_bytes());
        }
        // plist::Value is non_exhaustive; tag unknown future variants distinctly.
        _ => hasher.update([0xffu8]),
    }
}

fn inline_file_url(item: &Item) -> Option<String> {
    let bytes = item.entry(UTI_FILE_URL)?.get("data")?.as_data()?;
    let url = parse_file_url(bytes)?;
    Some(url)
}

fn change_id(board: &plist::Dictionary) -> Option<PasteboardChange> {
    let metadata = board.get("metadata")?.as_dictionary()?;
    metadata_change_id(metadata)
}

pub fn metadata_change_id(metadata: &plist::Dictionary) -> Option<PasteboardChange> {
    let count = metadata.get("changeCount")?.as_signed_integer()?;
    // RemoteXPC maps XPC null to an empty plist string; keep the typed
    // binary-plist encoding of every other nonce.
    let nonce = metadata
        .get("nonce")
        .filter(|value| value.as_string() != Some(""))
        .and_then(|value| {
            let mut binary = Vec::new();
            value.to_writer_binary(&mut binary).ok()?;
            Some(binary)
        });
    Some(PasteboardChange { nonce, count })
}

pub fn is_remote_refusal(reply: &Value) -> bool {
    let Some(error) = reply
        .as_dictionary()
        .and_then(|reply| reply.get("error"))
        .and_then(Value::as_dictionary)
    else {
        return false;
    };
    error.get("domain").and_then(Value::as_string) == Some(REMOTE_CLIPBOARD_DOMAIN)
        && error.get("code").and_then(Value::as_signed_integer) == Some(REMOTE_CLIPBOARD_CODE)
}

pub fn is_video(uti: &str) -> bool {
    uti.contains("movie")
        || uti.contains("video")
        || matches!(uti, "public.mpeg-4" | "public.avi" | "public.mpeg")
}

pub fn is_file_like(uti: &str) -> bool {
    matches!(uti, UTI_FILE_URL | UTI_URL)
        || uti.starts_with("com.adobe.pdf")
        || uti.starts_with("public.zip")
}

fn webarchive_image(archive: &[u8]) -> Option<(String, Vec<u8>)> {
    let archive = Value::from_reader(Cursor::new(archive)).ok()?;
    let archive = archive.as_dictionary()?;
    let resources = archive.get("WebSubresources")?.as_array()?;
    resources.iter().find_map(|resource| {
        let resource = resource.as_dictionary()?;
        let mime = resource.get("WebResourceMIMEType")?.as_string()?;
        let (uti, _) = IMAGE_FORMATS.iter().find(|(_, format)| *format == mime)?;
        let bytes = resource.get("WebResourceData")?.as_data()?;
        (!bytes.is_empty()).then(|| ((*uti).to_owned(), bytes.to_vec()))
    })
}

/// Builds the `RESOLVE` request that asks the phone to transcode one item's
/// representation (CopiaGo `file_transfer.rs::fetch_request`).
pub fn resolve_request(item_index: usize, uti: &str) -> XPCObject {
    idevice::xpc!({
        "command": "RESOLVE",
        "pasteboardName": GENERAL_PASTEBOARD,
        "itemIndex": item_index as i64,
        "type": uti,
    })
}

/// Resolves one transcoded representation (`RESOLVE` reply command is `DATA`
/// with the payload at the reply root). The reply carries no change ID, so the
/// caller re-lists before accepting the bytes.
pub async fn resolve_image<S>(stream: &mut S, item_index: usize, uti: &str) -> Result<Vec<u8>, PasteError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + Sync + fmt::Debug,
{
    send_request(stream, resolve_request(item_index, uti)).await?;
    let mut frames = ReplyFrames::new(stream);
    loop {
        let size = frames.wrapper_size(MAX_CONTENT_BODY).await?;
        if size == 0 {
            continue;
        }
        let mut body = vec![0u8; size as usize];
        frames.read(&mut body).await?;
        let value = decode_small(&body)?;
        let fields = value.as_dictionary().ok_or(PasteError::InvalidReply)?;
        if fields.is_empty() {
            continue;
        }
        if fields.get("command").and_then(XPCObject::as_string) != Some("DATA") {
            return Err(PasteError::InvalidReply);
        }
        let reply = value.to_plist();
        let bytes = reply
            .as_dictionary()
            .and_then(|reply| reply.get("data"))
            .and_then(Value::as_data)
            .ok_or(PasteError::DataUnavailable)?;
        if bytes.len() > MAX_ALTERNATE_IMAGE_BYTES {
            return Err(PasteError::TooLarge);
        }
        if bytes.is_empty() {
            return Err(PasteError::DataUnavailable);
        }
        return Ok(bytes.to_vec());
    }
}

/// Signature check for a transcoded image; the phone returns a fresh encode.
pub fn looks_like_alternate(uti: &str, bytes: &[u8]) -> bool {
    match uti {
        PNG_UTI => bytes.len() >= 33 && bytes.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR"),
        JPEG_UTI => bytes.len() > 3 && bytes.starts_with(b"\xff\xd8\xff"),
        _ => false,
    }
}

/// Builds the `PULL` request for a policy.
pub fn pull_request(policy: PullPolicy) -> XPCObject {
    let (name, options) = match policy {
        PullPolicy::AllPromised => ("allPromised", Dictionary::new()),
        PullPolicy::PromiseSecondary => ("promiseSecondary", Dictionary::new()),
        PullPolicy::AllResolved => ("allResolved", Dictionary::new()),
        PullPolicy::Threshold(bytes) => (
            "thresholdData",
            Dictionary::from_iter([("bytes".to_owned(), XPCObject::Int64(bytes))]),
        ),
    };
    let policy = Dictionary::from_iter([(name.to_owned(), XPCObject::Dictionary(options))]);
    idevice::xpc!({
        "command": "PULL",
        "pasteboardName": GENERAL_PASTEBOARD,
        "dataPolicy": XPCObject::Dictionary(policy),
    })
}

/// Sends the RemoteXPC handshake and one request on a write-only view of the
/// stream, so idevice 0.1.69 cannot consume reply frames while writing.
async fn send_request<S>(stream: &mut S, request: XPCObject) -> Result<(), PasteError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + Sync + fmt::Debug,
{
    let mut client = RemoteXpcClient::new(tokio::io::join(tokio::io::empty(), stream))
        .await
        .map_err(|_| PasteError::Request)?;
    client
        .do_handshake()
        .await
        .map_err(|_| PasteError::Request)?;
    client
        .send_object(request, true)
        .await
        .map_err(|_| PasteError::Request)
}

/// Performs one pasteboard pull on a freshly opened connection.
pub async fn pull<S>(stream: &mut S, policy: PullPolicy) -> Result<Snapshot, PasteError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + Sync + fmt::Debug,
{
    timeout(policy.timeout(), async {
        send_request(stream, pull_request(policy)).await?;
        pull_reply(stream, policy.max_body()).await
    })
    .await
    .map_err(|_| PasteError::TimedOut)?
}

async fn pull_reply<S>(stream: &mut S, max_body: u64) -> Result<Snapshot, PasteError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut frames = ReplyFrames::new(stream);
    loop {
        let size = frames.wrapper_size(max_body).await?;
        if size == 0 {
            // Root-stream keepalives carry no body.
            continue;
        }
        let mut body = vec![0u8; size as usize];
        frames.read(&mut body).await?;
        let value = decode_small(&body)?;
        let fields = value.as_dictionary().ok_or(PasteError::InvalidReply)?;
        if fields.is_empty() {
            continue;
        }
        let reply = value.to_plist();
        if fields.get("command").and_then(XPCObject::as_string) != Some("PULL_REPLY") {
            if is_remote_refusal(&reply) {
                return Ok(Snapshot::remote());
            }
            return Err(PasteError::InvalidReply);
        }
        return Snapshot::from_reply(reply).ok_or(PasteError::InvalidReply);
    }
}

/// Streams one supported file representation out of the pasteboard.
///
/// `expected` is `Some(size)` for a non-zero size reported by the description.
/// `cancelled` is polled between chunks; cancellation leaves `out` unfinished.
#[allow(clippy::too_many_arguments)]
pub async fn fetch_file<S, W>(
    stream: &mut S,
    uti: &str,
    expected: Option<u64>,
    change: Option<&PasteboardChange>,
    out: &mut W,
    progress: &mut (dyn FnMut(u64, u64) + Send),
    cancelled: &mut (dyn FnMut() -> bool + Send),
) -> Result<u64, PasteError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + Sync + fmt::Debug,
    W: AsyncWrite + Unpin,
{
    if expected.is_some_and(|size| size > MAX_FILE_SIZE) {
        return Err(PasteError::TooLarge);
    }
    if uti.is_empty() || uti.len() >= MAX_KEY_BYTES || uti.as_bytes().contains(&0) {
        return Err(PasteError::InvalidReply);
    }
    let request = pull_request(PullPolicy::Threshold(
        (expected.unwrap_or(MAX_FILE_SIZE) + 1) as i64,
    ));
    send_request(stream, request).await?;
    let max_body = file_wrapper_cap(expected);
    let mut frames = ReplyFrames::new(stream);
    loop {
        if cancelled() {
            return Err(PasteError::Cancelled);
        }
        // iOS may inline the whole file in one wrapper rather than streaming a
        // descriptor; the reply bounds the payload by the offer, plus metadata
        // (CopiaGo `file_transfer.rs::receive_reply`).
        let size = frames.wrapper_size(max_body).await?;
        if size == 0 {
            continue;
        }
        if let Some(bytes) = scan_file_payload(
            &mut frames,
            size,
            uti,
            change,
            expected,
            out,
            progress,
            cancelled,
        )
        .await?
        {
            return Ok(bytes);
        }
    }
}

/// Largest wrapper body a file reply may declare: the offered file size (or
/// the 1 GiB ceiling when the description omits it) plus metadata. The payload
/// itself is still checked against [`MAX_FILE_SIZE`] and the offer.
fn file_wrapper_cap(expected: Option<u64>) -> u64 {
    expected
        .unwrap_or(MAX_FILE_SIZE)
        .saturating_add(MAX_METADATA_BODY)
}

/// Follows only the `PULL_REPLY -> pasteboard -> items -> data -> entry`
/// path and streams the selected XPC `Data`. Container sizes allow unrelated
/// entries to be skipped without decoding them.
#[allow(clippy::too_many_arguments)]
async fn scan_file_payload<S, W>(
    frames: &mut ReplyFrames<'_, S>,
    size: u64,
    uti: &str,
    change: Option<&PasteboardChange>,
    expected: Option<u64>,
    out: &mut W,
    progress: &mut (dyn FnMut(u64, u64) + Send),
    cancelled: &mut (dyn FnMut() -> bool + Send),
) -> Result<Option<u64>, PasteError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut scan = Scan {
        frames,
        offset: 0,
        uti,
        change,
        expected,
        out,
        progress,
        cancelled,
        command_seen: false,
        entry_seen: false,
        payload_seen: false,
        written: None,
    };
    let mut header = [0u8; 8];
    scan.read(size, &mut header).await?;
    if header != XPC_HEADER || scan.word(size).await? != DICTIONARY {
        return Err(PasteError::InvalidReply);
    }
    let entries = scan.dictionary(Path::Root, size).await?;
    if scan.offset != size {
        return Err(PasteError::InvalidReply);
    }
    if entries == 0 {
        return Ok(None); // Empty-dictionary handshake or keepalive.
    }
    if !scan.command_seen {
        return Err(PasteError::InvalidReply);
    }
    scan.written.ok_or(PasteError::DataUnavailable).map(Some)
}

#[derive(Clone, Copy)]
enum Path {
    Root,
    Board,
    Item,
    Representations,
    Entry,
}

struct Scan<'a, 'stream, S: AsyncRead + AsyncWrite + Unpin, W: AsyncWrite + Unpin> {
    frames: &'a mut ReplyFrames<'stream, S>,
    offset: u64,
    uti: &'a str,
    change: Option<&'a PasteboardChange>,
    expected: Option<u64>,
    out: &'a mut W,
    progress: &'a mut (dyn FnMut(u64, u64) + Send),
    cancelled: &'a mut (dyn FnMut() -> bool + Send),
    command_seen: bool,
    entry_seen: bool,
    payload_seen: bool,
    written: Option<u64>,
}

impl<S: AsyncRead + AsyncWrite + Unpin, W: AsyncWrite + Unpin> Scan<'_, '_, S, W> {
    async fn dictionary(&mut self, path: Path, limit: u64) -> Result<u32, PasteError> {
        let (end, entries) = self.container(limit).await?;
        let mut key = [0u8; MAX_KEY_BYTES];
        let mut identity_field_seen = false;
        for _ in 0..entries {
            let length = self.key(end, &mut key).await?;
            let key = &key[..length];
            let tag = self.word(end).await?;
            match (path, key, tag) {
                (Path::Root, b"command", STRING) => self.command(end).await?,
                (Path::Root, b"command", _) => return Err(PasteError::InvalidReply),
                (Path::Root, b"pasteboard", DICTIONARY) => {
                    if std::mem::replace(&mut identity_field_seen, true) {
                        return Err(PasteError::InvalidReply);
                    }
                    Box::pin(self.dictionary(Path::Board, end)).await?;
                }
                (Path::Board, b"items", ARRAY) => self.items(end).await?,
                (Path::Board, b"metadata", _) if self.change.is_some() => {
                    if tag != DICTIONARY || std::mem::replace(&mut identity_field_seen, true) {
                        return Err(PasteError::InvalidReply);
                    }
                    self.check_change(end).await?;
                }
                (Path::Item, b"data", DICTIONARY) if !self.entry_seen => {
                    Box::pin(self.dictionary(Path::Representations, end)).await?;
                }
                (Path::Representations, key, DICTIONARY)
                    if !self.entry_seen && key == self.uti.as_bytes() =>
                {
                    // The first item with a dictionary entry for the requested
                    // UTI is selected even when that entry stays promised.
                    self.entry_seen = true;
                    Box::pin(self.dictionary(Path::Entry, end)).await?;
                }
                (Path::Entry, b"data", _) => self.payload(end, tag).await?,
                _ => self.skip_value(end, tag).await?,
            }
        }
        if self.offset != end {
            return Err(PasteError::InvalidReply);
        }
        Ok(entries)
    }

    async fn items(&mut self, limit: u64) -> Result<(), PasteError> {
        let (end, items) = self.container(limit).await?;
        for _ in 0..items {
            let tag = self.word(end).await?;
            if tag == DICTIONARY && !self.entry_seen {
                Box::pin(self.dictionary(Path::Item, end)).await?;
            } else {
                self.skip_value(end, tag).await?;
            }
        }
        if self.offset != end {
            return Err(PasteError::InvalidReply);
        }
        Ok(())
    }

    async fn command(&mut self, end: u64) -> Result<(), PasteError> {
        const EXPECTED: &[u8] = b"PULL_REPLY\0";
        let length = u64::from(self.word(end).await?);
        if self.command_seen || length != EXPECTED.len() as u64 {
            return Err(PasteError::InvalidReply);
        }
        let mut bytes = [0u8; 12];
        let bytes = &mut bytes[..padded(length) as usize];
        self.read(end, bytes).await?;
        if &bytes[..length as usize] != EXPECTED {
            return Err(PasteError::InvalidReply);
        }
        self.command_seen = true;
        Ok(())
    }

    async fn payload(&mut self, end: u64, tag: u32) -> Result<(), PasteError> {
        if std::mem::replace(&mut self.payload_seen, true) {
            return Err(PasteError::InvalidReply);
        }
        match tag {
            NULL => Ok(()), // An expired or unfulfilled promise may be null.
            FILE_TRANSFER => Err(PasteError::UnsupportedPayload),
            DATA => {
                let length = u64::from(self.word(end).await?);
                if length > MAX_FILE_SIZE {
                    return Err(PasteError::TooLarge);
                }
                if self.expected.is_some_and(|expected| length != expected) {
                    return Err(PasteError::SizeMismatch);
                }
                self.advance(end, padded(length))?;
                self.frames
                    .copy(length, self.out, self.progress, self.cancelled)
                    .await?;
                self.frames.skip(padded(length) - length).await?;
                self.written = Some(length);
                Ok(())
            }
            _ => Err(PasteError::InvalidReply),
        }
    }

    async fn check_change(&mut self, end: u64) -> Result<(), PasteError> {
        let length = u64::from(self.word(end).await?);
        if length > MAX_METADATA_BODY {
            return Err(PasteError::TooLarge);
        }
        let mut body = XPC_HEADER.to_vec();
        body.extend_from_slice(&DICTIONARY.to_le_bytes());
        body.extend_from_slice(&(length as u32).to_le_bytes());
        let header = body.len();
        body.resize(header + length as usize, 0);
        self.read(end, &mut body[header..]).await?;
        let value = decode_small(&body)?.to_plist();
        let metadata = value.as_dictionary().ok_or(PasteError::InvalidReply)?;
        if !metadata.contains_key("changeCount") && !metadata.contains_key("nonce") {
            return Ok(());
        }
        let change = metadata_change_id(metadata).ok_or(PasteError::InvalidReply)?;
        if Some(&change) != self.change {
            return Err(PasteError::OfferExpired);
        }
        Ok(())
    }

    async fn container(&mut self, limit: u64) -> Result<(u64, u32), PasteError> {
        let length = u64::from(self.word(limit).await?);
        let end = self.end(limit, length)?;
        let entries = self.word(end).await?;
        Ok((end, entries))
    }

    async fn key(&mut self, end: u64, key: &mut [u8]) -> Result<usize, PasteError> {
        for (index, byte) in key.iter_mut().enumerate() {
            self.read(end, std::slice::from_mut(byte)).await?;
            if *byte == 0 {
                let length = index as u64 + 1;
                self.skip(end, padded(length) - length).await?;
                return Ok(index);
            }
        }
        Err(PasteError::InvalidReply)
    }

    async fn skip_value(&mut self, end: u64, mut tag: u32) -> Result<(), PasteError> {
        while tag == FILE_TRANSFER {
            self.skip(end, 8).await?; // File-transfer message ID.
            tag = self.word(end).await?;
        }
        let bytes = match tag {
            STRING | DATA => padded(u64::from(self.word(end).await?)),
            ARRAY | DICTIONARY => u64::from(self.word(end).await?),
            _ => scalar_length(tag).ok_or(PasteError::InvalidReply)?,
        };
        self.skip(end, bytes).await
    }

    async fn word(&mut self, end: u64) -> Result<u32, PasteError> {
        let mut bytes = [0u8; 4];
        self.read(end, &mut bytes).await?;
        Ok(u32::from_le_bytes(bytes))
    }

    async fn read(&mut self, end: u64, out: &mut [u8]) -> Result<(), PasteError> {
        self.advance(end, out.len() as u64)?;
        self.frames.read(out).await
    }

    async fn skip(&mut self, end: u64, bytes: u64) -> Result<(), PasteError> {
        self.advance(end, bytes)?;
        self.frames.skip(bytes).await
    }

    fn advance(&mut self, end: u64, bytes: u64) -> Result<(), PasteError> {
        self.offset = self.end(end, bytes)?;
        Ok(())
    }

    fn end(&self, limit: u64, bytes: u64) -> Result<u64, PasteError> {
        self.offset
            .checked_add(bytes)
            .filter(|end| *end <= limit)
            .ok_or(PasteError::InvalidReply)
    }
}

fn padded(length: u64) -> u64 {
    length.next_multiple_of(4)
}

fn scalar_length(tag: u32) -> Option<u64> {
    Some(match tag {
        NULL => 0,
        BOOL => 4,
        INT64 | UINT64 | DOUBLE | DATE => 8,
        UUID => 16,
        _ => return None,
    })
}

/// Validates length-prefixed fields before invoking the normal decoder, whose
/// Data/String path allocates from the declared length before reading bytes.
pub fn decode_small(body: &[u8]) -> Result<XPCObject, PasteError> {
    let mut objects = body.strip_prefix(&XPC_HEADER).ok_or(PasteError::InvalidReply)?;
    check_object(&mut objects, 0)?;
    if !objects.is_empty() {
        return Err(PasteError::InvalidReply);
    }
    XPCObject::decode(body).map_err(|_| PasteError::InvalidReply)
}

fn check_object(input: &mut &[u8], depth: u8) -> Result<(), PasteError> {
    if depth >= 32 {
        return Err(PasteError::InvalidReply);
    }
    let tag = read_word(input)?;
    match tag {
        ARRAY | DICTIONARY => {
            let length = u64::from(read_word(input)?);
            let mut contents = consume(input, length)?;
            let entries = read_word(&mut contents)?;
            for _ in 0..entries {
                if tag == DICTIONARY {
                    let end = contents
                        .iter()
                        .position(|byte| *byte == 0)
                        .ok_or(PasteError::InvalidReply)?;
                    consume(&mut contents, padded(end as u64 + 1))?;
                }
                check_object(&mut contents, depth + 1)?;
            }
            if !contents.is_empty() {
                return Err(PasteError::InvalidReply);
            }
        }
        STRING | DATA => {
            let length = u64::from(read_word(input)?);
            consume(input, padded(length))?;
        }
        FILE_TRANSFER => {
            consume(input, 8)?;
            check_object(input, depth + 1)?;
        }
        _ => {
            consume(input, scalar_length(tag).ok_or(PasteError::InvalidReply)?)?;
        }
    }
    Ok(())
}

fn read_word(input: &mut &[u8]) -> Result<u32, PasteError> {
    Ok(u32::from_le_bytes(
        consume(input, 4)?.try_into().expect("four bytes"),
    ))
}

fn consume<'a>(input: &mut &'a [u8], length: u64) -> Result<&'a [u8], PasteError> {
    if length > input.len() as u64 {
        return Err(PasteError::InvalidReply);
    }
    let (head, tail) = input.split_at(length as usize);
    *input = tail;
    Ok(head)
}

/// Reads the HTTP/2 frames that carry wrapper-framed RemoteXPC replies.
pub struct ReplyFrames<'a, S: AsyncRead + AsyncWrite + Unpin> {
    stream: &'a mut S,
    buffer: Box<[u8; FRAME_BYTES]>,
    chunk: std::ops::Range<usize>,
    window_credit: [u32; 2],
    reply_ended: bool,
}

impl<'a, S: AsyncRead + AsyncWrite + Unpin> ReplyFrames<'a, S> {
    pub fn new(stream: &'a mut S) -> Self {
        Self {
            stream,
            buffer: Box::new([0; FRAME_BYTES]),
            chunk: 0..0,
            window_credit: [0; 2],
            reply_ended: false,
        }
    }

    /// Reads the next wrapper header and returns its declared body size.
    pub async fn wrapper_size(&mut self, max: u64) -> Result<u64, PasteError> {
        let mut wrapper = [0u8; 24];
        self.read(&mut wrapper).await?;
        if u32::from_le_bytes(wrapper[..4].try_into().expect("four bytes")) != WRAPPER_MAGIC {
            return Err(PasteError::InvalidReply);
        }
        let size = u64::from_le_bytes(wrapper[8..16].try_into().expect("eight bytes"));
        if size > max {
            return Err(PasteError::TooLarge);
        }
        Ok(size)
    }

    pub async fn read(&mut self, mut out: &mut [u8]) -> Result<(), PasteError> {
        while !out.is_empty() {
            let chunk = self.take(out.len() as u64).await?;
            let (prefix, rest) = out.split_at_mut(chunk.len());
            prefix.copy_from_slice(chunk);
            out = rest;
        }
        Ok(())
    }

    pub async fn skip(&mut self, mut count: u64) -> Result<(), PasteError> {
        while count != 0 {
            count -= self.take(count).await?.len() as u64;
        }
        Ok(())
    }

    pub async fn copy(
        &mut self,
        total_bytes: u64,
        out: &mut (impl AsyncWrite + Unpin),
        progress: &mut (dyn FnMut(u64, u64) + Send),
        cancelled: &mut (dyn FnMut() -> bool + Send),
    ) -> Result<(), PasteError> {
        let mut remaining = total_bytes;
        let mut last_report = Instant::now();
        progress(0, total_bytes);
        while remaining != 0 {
            if cancelled() {
                return Err(PasteError::Cancelled);
            }
            let chunk = self.take(remaining).await?;
            out.write_all(chunk).await.map_err(|_| PasteError::Destination)?;
            remaining -= chunk.len() as u64;
            if remaining == 0 || last_report.elapsed() >= PROGRESS_INTERVAL {
                progress(total_bytes - remaining, total_bytes);
                last_report = Instant::now();
            }
        }
        Ok(())
    }

    async fn take(&mut self, count: u64) -> Result<&[u8], PasteError> {
        while self.chunk.is_empty() {
            if self.reply_ended {
                return Err(PasteError::Truncated);
            }
            self.replenish().await?;
            self.pump().await?;
        }
        let end = self.chunk.start + (self.chunk.len() as u64).min(count) as usize;
        let start = std::mem::replace(&mut self.chunk.start, end);
        Ok(&self.buffer[start..end])
    }

    async fn pump(&mut self) -> Result<(), PasteError> {
        let mut header = [0u8; 9];
        self.stream
            .read_exact(&mut header)
            .await
            .map_err(PasteError::from_read)?;
        let len = frame_length(&header);
        if len > self.buffer.len() {
            return Err(PasteError::InvalidReply);
        }
        self.stream
            .read_exact(&mut self.buffer[..len])
            .await
            .map_err(PasteError::from_read)?;
        let stream = frame_stream(&header);
        let flags = header[4];
        match header[3] {
            0 => self.data(stream, flags, len)?,
            1 if stream == REPLY && flags & END_STREAM != 0 => self.reply_ended = true,
            3 if stream == ROOT || stream == REPLY => return Err(PasteError::Truncated),
            4 if stream != 0 || !len.is_multiple_of(6) || (flags & 1 != 0 && len != 0) => {
                return Err(PasteError::InvalidReply);
            }
            4 if flags & 1 == 0 => {
                write_frame(self.stream, 4, 1, 0, &[])
                    .await
                    .map_err(PasteError::from_read)?;
                self.stream.flush().await.map_err(PasteError::from_read)?;
            }
            6 if stream != 0 || len != 8 => return Err(PasteError::InvalidReply),
            6 if flags & 1 == 0 => {
                write_frame(self.stream, 6, 1, 0, &self.buffer[..len])
                    .await
                    .map_err(PasteError::from_read)?;
                self.stream.flush().await.map_err(PasteError::from_read)?;
            }
            7 => return Err(PasteError::Truncated),
            // The connection is receive-only after the request. Other control
            // frames, including peer WINDOW_UPDATEs, do not affect the reader.
            _ => {}
        }
        Ok(())
    }

    fn data(&mut self, stream: u32, flags: u8, len: usize) -> Result<(), PasteError> {
        let index = match stream {
            ROOT => 0,
            REPLY => 1,
            _ => return Err(PasteError::InvalidReply),
        };
        let chunk = if flags & PADDED == 0 {
            0..len
        } else {
            let end = len
                .checked_sub(usize::from(self.buffer[0]))
                .ok_or(PasteError::InvalidReply)?;
            if end == 0 {
                return Err(PasteError::InvalidReply);
            }
            1..end
        };
        // RFC 9113 counts the whole DATA payload, padding included, against
        // both windows. Acknowledge in batches well below the 1 MiB peer window.
        self.window_credit[index] = self.window_credit[index].wrapping_add(len as u32);
        if stream == REPLY {
            self.chunk = chunk;
            self.reply_ended = flags & END_STREAM != 0;
        }
        Ok(())
    }

    async fn replenish(&mut self) -> Result<(), PasteError> {
        let connection = self.window_credit.iter().sum::<u32>();
        if connection < WINDOW_BATCH {
            return Ok(());
        }
        write_frame(self.stream, 8, 0, 0, &connection.to_be_bytes())
            .await
            .map_err(PasteError::from_read)?;
        for (stream, credit) in [ROOT, REPLY]
            .into_iter()
            .zip(std::mem::take(&mut self.window_credit))
        {
            if credit != 0 {
                write_frame(self.stream, 8, 0, stream, &credit.to_be_bytes())
                    .await
                    .map_err(PasteError::from_read)?;
            }
        }
        self.stream.flush().await.map_err(PasteError::from_read)
    }
}

impl PasteError {
    fn from_read(error: std::io::Error) -> Self {
        match error.kind() {
            std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::ConnectionReset => Self::Truncated,
            _ => Self::Request,
        }
    }
}

fn frame_length(header: &[u8; 9]) -> usize {
    u32::from_be_bytes([0, header[0], header[1], header[2]]) as usize
}

fn frame_stream(header: &[u8; 9]) -> u32 {
    u32::from_be_bytes(header[5..].try_into().expect("four bytes")) & 0x7fff_ffff
}

async fn write_frame(
    stream: &mut (impl AsyncWrite + Unpin),
    kind: u8,
    flags: u8,
    id: u32,
    payload: &[u8],
) -> std::io::Result<()> {
    let mut header = [0u8; 9];
    header[..3].copy_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
    header[3] = kind;
    header[4] = flags;
    header[5..].copy_from_slice(&id.to_be_bytes());
    stream.write_all(&header).await?;
    stream.write_all(payload).await
}

// ---- file offers ----------------------------------------------------------

/// UTI of the file representation carried by a Files/Photos/CopiaGo-style copy.
pub fn file_content_type(snapshot: &Snapshot) -> Option<&str> {
    if !snapshot
        .types()
        .any(|uti| matches!(uti, FILE_DESCRIPTOR | FINODE_DESCRIPTOR))
    {
        return None;
    }
    // Python sorts the declared types before choosing the file representation.
    snapshot
        .types()
        .filter(|uti| !matches!(*uti, FILE_DESCRIPTOR | FINODE_DESCRIPTOR | PHOTO_IDENTIFIER))
        .min()
        .filter(|uti| !uti.is_empty())
}

/// Items that advertise a file descriptor plus at least one payload UTI.
pub fn file_offer_count(snapshot: &Snapshot) -> usize {
    snapshot
        .items
        .iter()
        .filter(|item| {
            item.declares(FILE_DESCRIPTOR) || item.declares(FINODE_DESCRIPTOR)
        })
        .filter(|item| {
            item.types
                .iter()
                .any(|uti| !uti.is_empty() && !matches!(
                    uti.as_str(),
                    FILE_DESCRIPTOR | FINODE_DESCRIPTOR | PHOTO_IDENTIFIER
                ))
        })
        .count()
}

#[derive(Clone, Debug)]
pub struct FileOffer {
    pub name: String,
    pub uti: String,
    /// Bytes, or zero when the phone has not reported a size.
    pub size: u64,
    pub change: Option<PasteboardChange>,
    pub data: Option<Vec<u8>>,
}

pub fn describe_file(
    mut snapshot: Snapshot,
    uti: String,
    change: Option<PasteboardChange>,
) -> FileOffer {
    let mut entry = snapshot.take_entry(&uti).unwrap_or_default();
    let data = entry.remove("data").and_then(Value::into_data);
    let size = data.as_ref().map_or_else(
        || {
            entry
                .get("size")
                .and_then(Value::as_unsigned_integer)
                .unwrap_or_default()
        },
        |bytes| bytes.len() as u64,
    );

    let extension = extension_for(&uti);
    let name = [FILE_DESCRIPTOR, FINODE_DESCRIPTOR]
        .into_iter()
        .find_map(|kind| {
            let bytes = snapshot.take_entry(kind)?.remove("data")?.into_data()?;
            let name = if kind == FINODE_DESCRIPTOR {
                finode_name(&bytes)?
            } else {
                descriptor_name(&bytes, extension)?
            };
            safe_name(&name, extension.unwrap_or("bin"))
        })
        .unwrap_or_else(|| fallback_name(extension.unwrap_or("bin")));

    FileOffer {
        name,
        uti,
        size,
        change: change.or(snapshot.change),
        data,
    }
}

fn finode_name(bytes: &[u8]) -> Option<String> {
    let archive = Value::from_reader(Cursor::new(bytes)).ok()?;
    let archive = archive.as_dictionary()?;
    let objects = archive.get("$objects")?.as_array()?;
    let resolve = |uid: &Value| objects.get(usize::try_from(uid.as_uid()?.get()).ok()?);

    // FINode archives an NSURL. Follow its references so unrelated strings and
    // bookmark data in the same object table cannot supply the display name.
    let top = archive.get("$top")?.as_dictionary()?;
    let node = resolve(top.get("root")?)?.as_dictionary()?;
    let url = resolve(node.get("FI URL")?)?.as_dictionary()?;
    let relative = resolve(url.get("NS.relative")?)?.as_string()?;
    let location = relative.strip_prefix("file://")?.split(['?', '#']).next()?;
    let (_, name) = location.rsplit_once('/')?;
    let mut encoded = name.bytes();
    let mut decoded = Vec::with_capacity(name.len());
    while let Some(byte) = encoded.next() {
        decoded.push(if byte == b'%' {
            let high = char::from(encoded.next()?).to_digit(16)?;
            let low = char::from(encoded.next()?).to_digit(16)?;
            (high * 16 + low) as u8
        } else {
            byte
        });
    }
    String::from_utf8(decoded).ok()
}

fn descriptor_name(archive: &[u8], expected_extension: Option<&str>) -> Option<String> {
    let mut archive = Value::from_reader(Cursor::new(archive))
        .ok()?
        .into_dictionary()?;
    let mut names = archive
        .remove("$objects")?
        .into_array()?
        .into_iter()
        .filter_map(Value::into_string)
        .filter(|name| {
            !name.contains('/')
                && name.rsplit_once('.').is_some_and(|(_, extension)| {
                    (1..=8).contains(&extension.len())
                        && extension.bytes().all(|byte| byte.is_ascii_alphanumeric())
                })
        });

    let first = names.next()?;
    let Some(expected) = expected_extension else {
        return Some(first);
    };
    let has_expected_extension = |name: &str| {
        name.rsplit_once('.')
            .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case(expected))
    };
    if has_expected_extension(&first) {
        return Some(first);
    }
    names
        .find(|name| has_expected_extension(name))
        .or(Some(first))
}

/// Extension table, first matching entry wins (copied from the protocol facts
/// in CopiaGo `copiago-core/src/clip.rs`).
pub const FILE_TYPES: &[(&str, &str)] = &[
    ("pdf", "com.adobe.pdf"),
    ("docx", "org.openxmlformats.wordprocessingml.document"),
    ("xlsx", "org.openxmlformats.spreadsheetml.sheet"),
    ("pptx", "org.openxmlformats.presentationml.presentation"),
    ("doc", "com.microsoft.word.doc"),
    ("xls", "com.microsoft.excel.xls"),
    ("ppt", "com.microsoft.powerpoint.ppt"),
    ("key", "com.apple.keynote.key"),
    ("pages", "com.apple.iwork.pages.pages"),
    ("numbers", "com.apple.iwork.numbers.numbers"),
    ("zip", "public.zip-archive"),
    ("html", "public.html"),
    ("txt", "public.plain-text"),
    ("rtf", "public.rtf"),
    ("json", "public.json"),
    ("yaml", "public.yaml"),
    ("yml", "public.yaml"),
    ("csv", "public.comma-separated-values-text"),
    ("mp4", "public.mpeg-4"),
    ("mov", "com.apple.quicktime-movie"),
    ("mp3", "public.mp3"),
    ("m4a", "public.mpeg-4-audio"),
    ("jpg", "public.jpeg"),
    ("png", "public.png"),
    ("heic", "public.heic"),
    ("tiff", "public.tiff"),
    ("gif", "com.compuserve.gif"),
    ("webp", "org.webmproject.webp"),
    ("xml", "public.xml"),
    ("svg", "public.svg-image"),
    ("md", "net.daringfireball.markdown"),
    ("txt", "public.utf8-plain-text"),
    ("jpeg", "public.jpeg"),
    ("htm", "public.html"),
];

pub fn extension_for(uti: &str) -> Option<&'static str> {
    FILE_TYPES.iter().find_map(|&(ext, ty)| (ty == uti).then_some(ext))
}

pub fn video_extension(uti: &str) -> &'static str {
    VIDEO_FORMATS
        .iter()
        .find_map(|&(ty, ext)| (ty == uti).then_some(ext))
        .or_else(|| extension_for(uti))
        .unwrap_or("bin")
}

/// Concrete pasteboard UTI for a file extension, falling back to `public.data`
/// (CopiaGo `file_send/archive.rs` direct-delivery selection).
pub fn uti_for_extension(extension: &str) -> &'static str {
    FILE_TYPES
        .iter()
        .find_map(|&(ext, ty)| ext.eq_ignore_ascii_case(extension).then_some(ty))
        .unwrap_or("public.data")
}

/// Inline `SET` request for one file representation: a single concrete UTI
/// whose entry carries the bytes (CopiaGo `rsd.rs::set_request`).
pub fn inline_set_request(uti: &str, bytes: Vec<u8>) -> XPCObject {
    let datum = idevice::xpc!({ "data": XPCObject::Data(bytes) });
    let data = Dictionary::from_iter([(uti.to_owned(), datum)]);
    let item = idevice::xpc!({
        "types": vec![uti.to_owned()],
        "data": XPCObject::Dictionary(data),
    });
    idevice::xpc!({
        "command": "SET",
        "pasteboardName": GENERAL_PASTEBOARD,
        "items": vec![item],
        "sourceMetadata": XPCObject::Null,
    })
}

/// Change ID from a `SET_REPLY` pasteboard dictionary, if the phone reported one.
pub fn reply_change(reply: &Value) -> Option<PasteboardChange> {
    let board = reply
        .as_dictionary()?
        .get("pasteboard")?
        .as_dictionary()?;
    change_id(board)
}

fn is_invalid_filename_char(character: char) -> bool {
    character <= '\u{1f}' || "<>:\"/\\|?*".contains(character)
}

fn sanitize_filename_chars(raw: &str) -> String {
    raw.replace(is_invalid_filename_char, "_")
}

/// Windows drive-like reserves include superscript digits.
fn is_reserved_dos_name(stem: &str) -> bool {
    let Some(device) = stem.split('.').next() else {
        return false;
    };
    let device = device.trim_end_matches(' ').to_ascii_uppercase();
    matches!(
        device.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || device
        .strip_prefix("COM")
        .or_else(|| device.strip_prefix("LPT"))
        .is_some_and(|number| {
            matches!(
                number,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

fn take_bounded_utf16(
    chars: impl Iterator<Item = char>,
    max_chars: usize,
    max_utf16: usize,
) -> String {
    let mut out = String::new();
    let mut utf16_count = 0;
    for character in chars.take(max_chars) {
        let units = character.len_utf16();
        if utf16_count + units > max_utf16 {
            break;
        }
        out.push(character);
        utf16_count += units;
    }
    out
}

/// Sanitized Windows leaf name, preserving the suffix or substituting
/// `fallback_extension` when it is missing. `None` when nothing usable remains.
pub fn safe_name(name: &str, fallback_extension: &str) -> Option<String> {
    const MAX_EXT_UTF16: usize = 32;
    const MAX_STEM_CHARS: usize = 120;
    const MAX_NAME_UTF16: usize = 255;

    let cleaned = sanitize_filename_chars(name);
    let cleaned = cleaned.trim_matches([' ', '.']);
    let (stem, raw_ext) = cleaned.rsplit_once('.').unwrap_or((cleaned, ""));
    if stem.is_empty() {
        return None;
    }

    let cleaned_fallback = sanitize_filename_chars(fallback_extension);
    let fallback = take_bounded_utf16(
        cleaned_fallback.trim_matches([' ', '.']).chars(),
        MAX_EXT_UTF16,
        MAX_EXT_UTF16,
    );
    let fallback = fallback.trim_end_matches([' ', '.']);
    let fallback = if fallback.is_empty() { "bin" } else { fallback };

    let bounded_ext = take_bounded_utf16(
        raw_ext.trim_matches([' ', '.']).chars(),
        MAX_EXT_UTF16,
        MAX_EXT_UTF16,
    );
    let trimmed_ext = bounded_ext.trim_end_matches([' ', '.']);
    let extension = if trimmed_ext.is_empty() {
        fallback
    } else {
        trimmed_ext
    };

    let reserved = is_reserved_dos_name(stem);
    let max_stem_utf16 = MAX_NAME_UTF16
        .saturating_sub(1)
        .saturating_sub(extension.encode_utf16().count());
    let stem = take_bounded_utf16(
        reserved.then_some('_').into_iter().chain(stem.chars()),
        MAX_STEM_CHARS,
        max_stem_utf16,
    );
    if stem.is_empty() {
        return None;
    }
    Some(format!("{stem}.{extension}"))
}

pub fn fallback_name(extension: &str) -> String {
    format!("iPhone {}.{}", local_timestamp(), extension)
}

fn local_timestamp() -> String {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    let mut local = std::mem::MaybeUninit::<SYSTEMTIME>::uninit();
    // SAFETY: GetLocalTime initializes the SYSTEMTIME at this writable pointer.
    let local = unsafe {
        GetLocalTime(local.as_mut_ptr());
        local.assume_init()
    };
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute, local.wSecond,
    )
}

// ---- text helpers ---------------------------------------------------------

pub fn decode_text(data: &Value) -> Option<String> {
    let text = match data {
        Value::Data(bytes) => String::from_utf8(bytes.clone()).ok()?,
        Value::String(text) => text.clone(),
        _ => return None,
    };
    (!text.contains('\0')
        && !text
            .trim_matches(['\u{fffc}', ' ', '\t', '\r', '\n'])
            .is_empty())
    .then_some(text)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextTarget {
    pub index: usize,
    pub uti: &'static str,
}

/// First item declaring one of the inline text UTIs.
pub fn inline_text_target(listing: &Snapshot) -> Option<TextTarget> {
    listing.items.iter().find_map(|item| {
        let uti = INLINE_TEXT.into_iter().find(|uti| item.declares(uti))?;
        Some(TextTarget {
            index: item.index,
            uti,
        })
    })
}

/// `promiseSecondary` returns each item's first representation. Only use it
/// as a probe when no raster, file or video copy is declared and no item has
/// plain text as its first type, and only when a change ID exists to verify
/// the reply against.
pub fn text_probe_eligible(listing: &Snapshot) -> bool {
    listing.change.is_some()
        && !listing.declares_image()
        && !listing.declares_file()
        && !listing.types().any(is_video)
        && !listing.items.iter().any(|item| {
            item.types
                .first()
                .is_some_and(|t| INLINE_TEXT.contains(&t.as_str()))
        })
}

pub fn secondary_text_target(listing: &Snapshot) -> Option<TextTarget> {
    if !text_probe_eligible(listing) {
        return None;
    }
    inline_text_target(listing)
}

pub fn primary_is_webarchive(listing: &Snapshot) -> bool {
    listing
        .items
        .iter()
        .any(|item| item.types.first().is_some_and(|t| t == WEB_ARCHIVE))
}

// ---- path / URL helpers ---------------------------------------------------

/// Parses a `public.file-url` payload (plain UTF-8 `file://...` or an absolute
/// path as iOS re-exports it, NUL-tolerant) into an absolute filesystem path.
/// Returns `None` for non-file URLs.
pub fn parse_file_url(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    let trimmed = text.trim_matches(|c: char| c == '\0' || c.is_whitespace());
    let rest = match trimmed.strip_prefix("file://") {
        Some(rest) => rest.strip_prefix("localhost").unwrap_or(rest),
        None if trimmed.starts_with('/') => trimmed,
        None => return None,
    };
    let end = rest.find(['?', '#']).unwrap_or(rest.len());
    let path_part = &rest[..end];
    if !path_part.starts_with('/') {
        return None;
    }
    let decoded = percent_decode_bytes(path_part.as_bytes())?;
    let path = String::from_utf8(decoded).ok()?;
    Some(path)
}

fn percent_decode_bytes(input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'%' {
            if i + 2 >= input.len() {
                return None;
            }
            let hi = (input[i + 1] as char).to_digit(16)?;
            let lo = (input[i + 2] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(input[i]);
            i += 1;
        }
    }
    Some(out)
}

/// Formats bytes as lowercase hex for log lines.
pub fn hex_encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0x0F) as usize] as char);
    }
    out
}

/// Small adapter so `std::fs::File` can be the destination of the streaming
/// payload copy without pulling tokio's `fs` feature.
pub struct FileSink {
    file: std::fs::File,
    hasher: Sha256,
}

impl FileSink {
    pub fn new(file: std::fs::File) -> Self {
        Self {
            file,
            hasher: Sha256::new(),
        }
    }

    /// SHA-256 of every byte written so far.
    pub fn digest(&self) -> [u8; 32] {
        self.hasher.clone().finalize().into()
    }

    pub fn sync_all(self) -> std::io::Result<()> {
        self.file.sync_all()
    }
}

impl AsyncWrite for FileSink {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        std::task::Poll::Ready(match this.file.write(buf) {
            Ok(written) => {
                this.hasher.update(&buf[..written]);
                Ok(written)
            }
            Err(error) => Err(error),
        })
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    fn pad4(len: usize) -> usize {
        (4 - len % 4) % 4
    }

    fn xpc_string(value: &str) -> Vec<u8> {
        let mut bytes = value.as_bytes().to_vec();
        bytes.push(0);
        let pad = pad4(bytes.len());
        let mut out = Vec::new();
        out.extend_from_slice(&STRING.to_le_bytes());
        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(&bytes);
        out.resize(out.len() + pad, 0);
        out
    }

    fn xpc_data(data: &[u8]) -> Vec<u8> {
        let pad = pad4(data.len());
        let mut out = Vec::new();
        out.extend_from_slice(&DATA.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
        out.resize(out.len() + pad, 0);
        out
    }

    fn xpc_int64(value: i64) -> Vec<u8> {
        let mut out = INT64.to_le_bytes().to_vec();
        out.extend_from_slice(&value.to_le_bytes());
        out
    }

    fn xpc_null() -> Vec<u8> {
        NULL.to_le_bytes().to_vec()
    }

    fn xpc_file_transfer() -> Vec<u8> {
        let mut out = FILE_TRANSFER.to_le_bytes().to_vec();
        out.extend_from_slice(&7u64.to_le_bytes());
        out.extend_from_slice(&xpc_null());
        out
    }

    fn xpc_dict(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let mut body = (entries.len() as u32).to_le_bytes().to_vec();
        for (key, value) in entries {
            body.extend_from_slice(key.as_bytes());
            body.push(0);
            let pad = pad4(key.len() + 1);
            body.resize(body.len() + pad, 0);
            body.extend_from_slice(value);
        }
        let mut out = DICTIONARY.to_le_bytes().to_vec();
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&body);
        out
    }

    fn xpc_array(items: &[Vec<u8>]) -> Vec<u8> {
        let mut body = (items.len() as u32).to_le_bytes().to_vec();
        for item in items {
            body.extend_from_slice(item);
        }
        let mut out = ARRAY.to_le_bytes().to_vec();
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&body);
        out
    }

    fn xpc_body(object: Vec<u8>) -> Vec<u8> {
        let mut out = XPC_HEADER.to_vec();
        out.extend_from_slice(&object);
        out
    }

    fn data_frame(stream: u32, flags: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(9 + payload.len());
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
        out.push(0);
        out.push(flags);
        out.extend_from_slice(&stream.to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn wrapper(body: &[u8]) -> Vec<u8> {
        let mut out = vec![0u8; 24];
        out[..4].copy_from_slice(&WRAPPER_MAGIC.to_le_bytes());
        out[8..16].copy_from_slice(&(body.len() as u64).to_le_bytes());
        out
    }

    /// Reply bytes for one wrapper-framed XPC message on stream 3, split into
    /// DATA frames of at most `chunk` bytes with END_STREAM on the last.
    fn reply_stream(body: &[u8], chunk: usize) -> Vec<u8> {
        let mut bytes = wrapper(body);
        bytes.extend_from_slice(body);
        let mut out = Vec::new();
        let pieces: Vec<&[u8]> = bytes.chunks(chunk).collect();
        for (index, piece) in pieces.iter().enumerate() {
            let flags = if index + 1 == pieces.len() { END_STREAM } else { 0 };
            out.extend_from_slice(&data_frame(REPLY, flags, piece));
        }
        out
    }

    fn spawn_peer(reply: Vec<u8>) -> tokio::io::DuplexStream {
        let (client, mut peer) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            let _ = peer.write_all(&reply).await;
            let _ = peer.shutdown().await;
            // Keep the read half open and drain client frames so window
            // updates from the reader do not fail on a closed peer.
            let mut discard = [0u8; 4096];
            while let Ok(read) = peer.read(&mut discard).await {
                if read == 0 {
                    break;
                }
            }
        });
        client
    }

    fn pull_reply_body(metadata: Option<Vec<u8>>, items: Vec<Vec<u8>>) -> Vec<u8> {
        let items = xpc_array(&items);
        let mut board_entries: Vec<(&str, Vec<u8>)> = vec![("items", items)];
        if let Some(metadata) = metadata {
            board_entries.insert(0, ("metadata", metadata));
        }
        let board = xpc_dict(&board_entries);
        xpc_body(xpc_dict(&[
            ("command", xpc_string("PULL_REPLY")),
            ("pasteboard", board),
        ]))
    }

    fn text_item(uti: &str, text: &str) -> Vec<u8> {
        let entry = xpc_dict(&[("data", xpc_data(text.as_bytes()))]);
        let data = xpc_dict(&[(uti, entry)]);
        xpc_dict(&[
            ("types", xpc_array(&[xpc_string(uti)])),
            ("data", data),
        ])
    }

    #[test]
    fn pull_request_shapes_match_policy() {
        let all = pull_request(PullPolicy::AllPromised);
        let dict = all.as_dictionary().expect("dictionary");
        assert_eq!(
            dict.get("command").and_then(XPCObject::as_string),
            Some("PULL")
        );
        assert_eq!(
            dict.get("pasteboardName").and_then(XPCObject::as_string),
            Some("general")
        );
        let policy = dict
            .get("dataPolicy")
            .and_then(XPCObject::as_dictionary)
            .expect("dataPolicy");
        assert_eq!(policy.len(), 1);
        assert!(policy.get("allPromised").is_some());

        let threshold = pull_request(PullPolicy::Threshold(1025));
        let policy = threshold
            .as_dictionary()
            .and_then(|d| d.get("dataPolicy"))
            .and_then(XPCObject::as_dictionary)
            .and_then(|d| d.get("thresholdData"))
            .and_then(XPCObject::as_dictionary)
            .expect("thresholdData");
        assert!(matches!(policy.get("bytes"), Some(XPCObject::Int64(1025))));

        assert_eq!(
            PullPolicy::AllPromised.timeout(),
            Duration::from_secs(8)
        );
        assert_eq!(
            PullPolicy::PromiseSecondary.timeout(),
            Duration::from_secs(15)
        );
        assert_eq!(PullPolicy::AllResolved.timeout(), Duration::from_secs(30));
        assert_eq!(PullPolicy::AllPromised.max_body(), MAX_METADATA_BODY);
        assert_eq!(PullPolicy::AllResolved.max_body(), MAX_CONTENT_BODY);
    }

    #[tokio::test]
    async fn pull_parses_listing_change_and_text() {
        let metadata = xpc_dict(&[
            ("changeCount", xpc_int64(5)),
            ("nonce", xpc_string("nonce-a")),
        ]);
        let body = pull_reply_body(
            Some(metadata),
            vec![text_item("public.utf8-plain-text", "halo dari iPhone")],
        );
        let mut stream = spawn_peer(reply_stream(&body, 1024));
        let mut snapshot = pull(&mut stream, PullPolicy::AllPromised)
            .await
            .expect("pull");
        assert!(!snapshot.remote);
        let change = snapshot.change.clone().expect("change");
        assert_eq!(change.count, 5);
        assert_eq!(change.nonce.as_deref(), Some(xpc_string_bytes("nonce-a").as_slice()));
        assert_eq!(snapshot.item_count(), 1);
        assert_eq!(snapshot.take_text().as_deref(), Some("halo dari iPhone"));
    }

    fn xpc_string_bytes(value: &str) -> Vec<u8> {
        let mut binary = Vec::new();
        Value::String(value.to_string())
            .to_writer_binary(&mut binary)
            .expect("binary plist");
        binary
    }

    #[tokio::test]
    async fn pull_recognises_remote_refusal() {
        let body = xpc_body(xpc_dict(&[(
            "error",
            xpc_dict(&[
                ("domain", xpc_string(REMOTE_CLIPBOARD_DOMAIN)),
                ("code", xpc_int64(REMOTE_CLIPBOARD_CODE)),
            ]),
        )]));
        let mut stream = spawn_peer(reply_stream(&body, 512));
        let snapshot = pull(&mut stream, PullPolicy::AllPromised)
            .await
            .expect("remote snapshot");
        assert!(snapshot.remote);
        assert!(snapshot.change.is_none());
    }

    #[tokio::test]
    async fn pull_skips_root_keepalive_frames_and_handles_padding() {
        let body = pull_reply_body(None, vec![text_item("public.utf8-plain-text", "ok")]);
        let mut stream_bytes = Vec::new();
        // Root-stream DATA and a keepalive wrapper (size 0) must be ignored.
        stream_bytes.extend_from_slice(&data_frame(ROOT, 0, b"root noise"));
        let mut keepalive = vec![0u8; 24];
        keepalive[..4].copy_from_slice(&WRAPPER_MAGIC.to_le_bytes());
        stream_bytes.extend_from_slice(&data_frame(REPLY, 0, &keepalive));
        // A padded DATA frame carrying the reply.
        let mut reply = wrapper(&body);
        reply.extend_from_slice(&body);
        let mut padded_payload = vec![5u8];
        padded_payload.extend_from_slice(&reply);
        padded_payload.extend_from_slice(&[0u8; 5]);
        stream_bytes.extend_from_slice(&data_frame(REPLY, PADDED | END_STREAM, &padded_payload));
        let mut stream = spawn_peer(stream_bytes);
        let snapshot = pull(&mut stream, PullPolicy::AllPromised)
            .await
            .expect("padded reply");
        assert_eq!(snapshot.item_count(), 1);
    }

    #[tokio::test]
    async fn pull_rejects_oversized_body() {
        let body = vec![0u8; (MAX_METADATA_BODY + 1) as usize];
        let mut stream = spawn_peer(reply_stream(&body, 4096));
        let error = pull(&mut stream, PullPolicy::AllPromised)
            .await
            .expect_err("oversized");
        assert_eq!(error, PasteError::TooLarge);
    }

    #[tokio::test]
    async fn fetch_streams_file_and_checks_change() {
        let data: Vec<u8> = (0..70_000u32).map(|i| (i % 251) as u8).collect();
        let metadata = xpc_dict(&[
            ("changeCount", xpc_int64(9)),
            ("nonce", xpc_string("nonce-b")),
        ]);
        let entry = xpc_dict(&[("data", xpc_data(&data))]);
        let item = xpc_dict(&[
            ("types", xpc_array(&[xpc_string("com.adobe.pdf")])),
            ("data", xpc_dict(&[("com.adobe.pdf", entry)])),
        ]);
        let body = pull_reply_body(Some(metadata), vec![item]);
        let change = PasteboardChange {
            nonce: Some(xpc_string_bytes("nonce-b")),
            count: 9,
        };
        let mut stream = spawn_peer(reply_stream(&body, 16 * 1024));
        let mut out = Vec::new();
        let mut reports = Vec::new();
        let mut progress = |done: u64, total: u64| reports.push((done, total));
        let mut cancelled = || false;
        let bytes = fetch_file(
            &mut stream,
            "com.adobe.pdf",
            Some(data.len() as u64),
            Some(&change),
            &mut out,
            &mut progress,
            &mut cancelled,
        )
        .await
        .expect("fetch");
        assert_eq!(bytes, data.len() as u64);
        assert_eq!(out, data);
        assert_eq!(reports.first(), Some(&(0, data.len() as u64)));
        assert_eq!(reports.last(), Some(&(data.len() as u64, data.len() as u64)));
    }

    fn file_reply(data: Option<Vec<u8>>, change_count: Option<i64>) -> (Vec<u8>, PasteboardChange) {
        let metadata = xpc_dict(&[
            ("changeCount", xpc_int64(change_count.unwrap_or(9))),
            ("nonce", xpc_string("nonce-b")),
        ]);
        let entry = match data {
            Some(data) => xpc_dict(&[("data", xpc_data(&data))]),
            None => xpc_dict(&[("size", xpc_int64(1234))]),
        };
        let item = xpc_dict(&[
            ("types", xpc_array(&[xpc_string("com.adobe.pdf")])),
            ("data", xpc_dict(&[("com.adobe.pdf", entry)])),
        ]);
        let body = pull_reply_body(Some(metadata), vec![item]);
        (
            body,
            PasteboardChange {
                nonce: Some(xpc_string_bytes("nonce-b")),
                count: change_count.unwrap_or(9),
            },
        )
    }

    async fn fetch(stream_bytes: &[u8], expected: Option<u64>, change: Option<&PasteboardChange>) -> Result<(u64, Vec<u8>), PasteError> {
        let mut stream = spawn_peer(stream_bytes.to_vec());
        let mut out = Vec::new();
        let mut progress = |_done: u64, _total: u64| {};
        let mut cancelled = || false;
        let bytes = fetch_file(
            &mut stream,
            "com.adobe.pdf",
            expected,
            change,
            &mut out,
            &mut progress,
            &mut cancelled,
        )
        .await?;
        Ok((bytes, out))
    }

    #[tokio::test]
    async fn fetch_rejects_change_size_and_missing_payload() {
        let (body, change) = file_reply(Some(vec![1, 2, 3, 4]), Some(9));
        let wrong = PasteboardChange {
            count: 10,
            ..change.clone()
        };
        let frames = reply_stream(&body, 128);
        assert_eq!(
            fetch(&frames, Some(4), Some(&wrong)).await.expect_err("stale"),
            PasteError::OfferExpired
        );
        assert_eq!(
            fetch(&frames, Some(5), Some(&change)).await.expect_err("size"),
            PasteError::SizeMismatch
        );
        let (body, change) = file_reply(None, Some(9));
        assert_eq!(
            fetch(&reply_stream(&body, 128), None, Some(&change))
                .await
                .expect_err("missing"),
            PasteError::DataUnavailable
        );
    }

    #[tokio::test]
    async fn fetch_reports_null_and_file_transfer_payloads() {
        let descriptor_null = xpc_body(xpc_dict(&[
            ("command", xpc_string("PULL_REPLY")),
            (
                "pasteboard",
                xpc_dict(&[(
                    "items",
                    xpc_array(&[xpc_dict(&[
                        ("types", xpc_array(&[xpc_string("com.adobe.pdf")])),
                        (
                            "data",
                            xpc_dict(&[(
                                "com.adobe.pdf",
                                xpc_dict(&[("data", xpc_null())]),
                            )]),
                        ),
                    ])]),
                )]),
            ),
        ]));
        let (_, change) = file_reply(Some(vec![1]), None);
        let null_frames = reply_stream(&descriptor_null, 128);
        assert_eq!(
            fetch(&null_frames, None, Some(&change)).await.expect_err("null"),
            PasteError::DataUnavailable
        );
        let transfer_body = xpc_body(xpc_dict(&[
            ("command", xpc_string("PULL_REPLY")),
            (
                "pasteboard",
                xpc_dict(&[(
                    "items",
                    xpc_array(&[xpc_dict(&[
                        ("types", xpc_array(&[xpc_string("com.adobe.pdf")])),
                        (
                            "data",
                            xpc_dict(&[(
                                "com.adobe.pdf",
                                xpc_dict(&[("data", xpc_file_transfer())]),
                            )]),
                        ),
                    ])]),
                )]),
            ),
        ]));
        assert_eq!(
            fetch(&reply_stream(&transfer_body, 128), None, Some(&change))
                .await
                .expect_err("transfer"),
            PasteError::UnsupportedPayload
        );
    }

    #[tokio::test]
    async fn fetch_truncated_reply_reports_truncated() {
        let (body, change) = file_reply(Some(vec![7u8; 4096]), None);
        let mut bytes = wrapper(&body);
        bytes.extend_from_slice(&body[..1024]);
        let frames = data_frame(REPLY, END_STREAM, &bytes);
        assert_eq!(
            fetch(&frames, None, Some(&change)).await.expect_err("truncated"),
            PasteError::Truncated
        );
    }

    #[test]
    fn file_wrapper_cap_tracks_offer_with_metadata_and_one_gib_ceiling() {
        assert_eq!(file_wrapper_cap(None), MAX_FILE_SIZE + MAX_METADATA_BODY);
        assert_eq!(
            file_wrapper_cap(Some(261_248_400)),
            261_248_400 + MAX_METADATA_BODY
        );
        assert_eq!(
            file_wrapper_cap(Some(MAX_FILE_SIZE)),
            MAX_FILE_SIZE + MAX_METADATA_BODY
        );
    }

    #[tokio::test]
    async fn fetch_accepts_large_inline_wrapper_and_rejects_one_over_the_offer() {
        let large = 261_248_400u64;
        let mut header = vec![0u8; 24];
        header[..4].copy_from_slice(&WRAPPER_MAGIC.to_le_bytes());
        header[8..16].copy_from_slice(&large.to_le_bytes());
        // The wrapper is within the offer's bound, so the sync reader only
        // runs out of frames (the old fixed 66 MiB cap returned TooLarge here).
        let frames = data_frame(REPLY, END_STREAM, &header);
        assert_eq!(
            fetch(&frames, Some(large), None).await.expect_err("short body"),
            PasteError::Truncated
        );
        header[8..16].copy_from_slice(&(large + MAX_METADATA_BODY + 1).to_le_bytes());
        let frames = data_frame(REPLY, END_STREAM, &header);
        assert_eq!(
            fetch(&frames, Some(large), None).await.expect_err("over cap"),
            PasteError::TooLarge
        );
    }

    #[test]
    fn decode_small_rejects_lying_lengths() {
        let mut body = xpc_body(xpc_dict(&[("command", xpc_string("x"))]));
        // Corrupt the outer dictionary length to a huge value.
        body[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(decode_small(&body).expect_err("length"), PasteError::InvalidReply);
    }

    #[test]
    fn content_type_ignores_descriptors_and_photo_identifier() {
        let body = pull_reply_body(
            None,
            vec![xpc_dict(&[
                (
                    "types",
                    xpc_array(&[
                        xpc_string(FILE_DESCRIPTOR),
                        xpc_string(PHOTO_IDENTIFIER),
                        xpc_string("public.heic"),
                        xpc_string("com.adobe.pdf"),
                    ]),
                ),
                ("data", xpc_dict(&[])),
            ])],
        );
        let snapshot = Snapshot::from_reply(decode_small(&body).expect("decode").to_plist())
            .expect("snapshot");
        assert_eq!(file_content_type(&snapshot), Some("com.adobe.pdf"));
        assert!(snapshot.declares_file());
        assert_eq!(file_offer_count(&snapshot), 1);
    }

    #[test]
    fn describe_uses_finode_url_and_sanitizes_name() {
        let mut node = plist::Dictionary::new();
        node.insert("FI URL".into(), Value::Uid(plist::Uid::new(2)));
        let mut url_ref = plist::Dictionary::new();
        url_ref.insert("NS.relative".into(), Value::Uid(plist::Uid::new(3)));
        let mut top = plist::Dictionary::new();
        top.insert("root".into(), Value::Uid(plist::Uid::new(1)));
        let mut archive = plist::Dictionary::new();
        archive.insert(
            "$objects".into(),
            Value::Array(vec![
                Value::String("$null".into()),
                Value::Dictionary(node),
                Value::Dictionary(url_ref),
                Value::String(
                    "file:///private/var/mobile/Library/Mobile%20Documents/com~apple~CloudDocs/Laporan%20Akhir.pdf?x=1"
                        .into(),
                ),
            ]),
        );
        archive.insert("$top".into(), Value::Dictionary(top));
        let mut finode = Vec::new();
        Value::Dictionary(archive)
            .to_writer_binary(&mut finode)
            .expect("finode archive");

        let body = pull_reply_body(
            Some(xpc_dict(&[("changeCount", xpc_int64(3))])),
            vec![xpc_dict(&[
                (
                    "types",
                    xpc_array(&[
                        xpc_string(FINODE_DESCRIPTOR),
                        xpc_string("com.adobe.pdf"),
                    ]),
                ),
                (
                    "data",
                    xpc_dict(&[
                        (
                            FINODE_DESCRIPTOR,
                            xpc_dict(&[("data", xpc_data(&finode))]),
                        ),
                        (
                            "com.adobe.pdf",
                            xpc_dict(&[("size", xpc_int64(200_000))]),
                        ),
                    ]),
                ),
            ])],
        );
        let snapshot = Snapshot::from_reply(decode_small(&body).expect("decode").to_plist())
            .expect("snapshot");
        assert_eq!(file_content_type(&snapshot), Some("com.adobe.pdf"));
        let change = snapshot.change.clone();
        let offer = describe_file(snapshot.clone(), "com.adobe.pdf".into(), change);
        assert_eq!(offer.name, "Laporan Akhir.pdf");
        assert_eq!(offer.size, 200_000);
        assert!(offer.data.is_none());
        assert_eq!(offer.change, snapshot.change);

        assert_eq!(
            safe_name("laporan: akhir?.pdf", "pdf").as_deref(),
            Some("laporan_ akhir_.pdf")
        );
        assert_eq!(safe_name("CON", "txt").as_deref(), Some("_CON.txt"));
        assert_eq!(safe_name("photo", "heic").as_deref(), Some("photo.heic"));
        assert_eq!(safe_name("...", "pdf"), None);
        assert_eq!(safe_name("com1.txt", "txt").as_deref(), Some("_com1.txt"));
        // DOS device names take the fallback extension when the suffix is missing.
        assert_eq!(safe_name("NUL", "bin").as_deref(), Some("_NUL.bin"));
        assert_eq!(safe_name("a/b?c", "pdf").as_deref(), Some("a_b_c.pdf"));
    }

    #[test]
    fn text_helpers_decode_and_target() {
        let body = pull_reply_body(
            Some(xpc_dict(&[("changeCount", xpc_int64(1))])),
            vec![xpc_dict(&[
                (
                    "types",
                    xpc_array(&[
                        xpc_string("com.apple.webarchive"),
                        xpc_string("public.utf8-plain-text"),
                    ]),
                ),
                (
                    "data",
                    xpc_dict(&[("public.utf8-plain-text", xpc_dict(&[("data", xpc_data(b"catatan"))]))]),
                ),
            ])],
        );
        let listing = Snapshot::from_reply(decode_small(&body).expect("decode").to_plist())
            .expect("snapshot");
        assert!(listing.declares_text());
        assert!(text_probe_eligible(&listing));
        assert!(primary_is_webarchive(&listing));
        assert_eq!(
            secondary_text_target(&listing),
            Some(TextTarget {
                index: 0,
                uti: "public.utf8-plain-text"
            })
        );
        assert_eq!(decode_text(&Value::String("  \u{fffc} ".into())), None);
        assert!(decode_text(&Value::Data(b"ok".to_vec())).is_some());
        assert!(decode_text(&Value::Data(vec![0, 1])).is_none());
        assert!(decode_text(&Value::String("a\0b".into())).is_none());
    }

    #[test]
    fn file_url_parsing_decodes_percent_escapes() {
        let path = "/private/var/mobile/Containers/Data/tmp/ifluent-1/foto ü 写真 #1.jpg";
        let url = "file:///private/var/mobile/Containers/Data/tmp/ifluent-1/foto%20%C3%BC%20%E5%86%99%E7%9C%9F%20%231.jpg";
        assert_eq!(parse_file_url(url.as_bytes()).as_deref(), Some(path));
        assert_eq!(parse_file_url(b"https://example.com/file"), None);
        assert_eq!(parse_file_url(b"file://host/share/x"), None);
        assert_eq!(parse_file_url(b"file:///bad%zz"), None);
        // iOS returns the staged path without the scheme in pasteboard listings.
        assert_eq!(
            parse_file_url(b"/private/var/tmp/com.apple.CoreDevice/ifluent-1/a b.bin\0").as_deref(),
            Some("/private/var/tmp/com.apple.CoreDevice/ifluent-1/a b.bin")
        );
        assert_eq!(
            parse_file_url(b"/private/var/tmp/com.apple.CoreDevice/a%20b.bin").as_deref(),
            Some("/private/var/tmp/com.apple.CoreDevice/a b.bin")
        );
        assert_eq!(parse_file_url(b"relative/path"), None);
    }

    #[test]
    fn extension_table_matches_legacy_preference() {
        assert_eq!(extension_for("public.jpeg"), Some("jpg"));
        assert_eq!(extension_for("public.plain-text"), Some("txt"));
        assert_eq!(extension_for("public.utf8-plain-text"), Some("txt"));
        assert_eq!(extension_for("public.html"), Some("html"));
        assert_eq!(extension_for("com.unknown"), None);
    }

    fn snapshot_from_items(items: Vec<Vec<u8>>) -> Snapshot {
        let body = pull_reply_body(Some(xpc_dict(&[("changeCount", xpc_int64(4))])), items);
        Snapshot::from_reply(decode_small(&body).expect("decode").to_plist()).expect("snapshot")
    }

    #[test]
    fn signature_tracks_content_types_and_positions() {
        let plain = snapshot_from_items(vec![text_item("public.utf8-plain-text", "halo")]);
        let same = snapshot_from_items(vec![text_item("public.utf8-plain-text", "halo")]);
        let other_text = snapshot_from_items(vec![text_item("public.utf8-plain-text", "hallo")]);
        let other_type = snapshot_from_items(vec![text_item("public.plain-text", "halo")]);
        let two = snapshot_from_items(vec![
            text_item("public.utf8-plain-text", "halo"),
            text_item("public.utf8-plain-text", "dua"),
        ]);
        let swapped = snapshot_from_items(vec![
            text_item("public.utf8-plain-text", "dua"),
            text_item("public.utf8-plain-text", "halo"),
        ]);
        let empty = snapshot_from_items(Vec::new());
        assert_eq!(plain.signature(), same.signature());
        assert_ne!(plain.signature(), other_text.signature());
        assert_ne!(plain.signature(), other_type.signature());
        assert_ne!(two.signature(), swapped.signature());
        assert_ne!(empty.signature(), plain.signature());
        assert_ne!(
            two.signature(),
            empty.signature(),
            "item count participates in the signature"
        );
    }

    fn image_item_with(types: &[&str], entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let data = xpc_dict(entries);
        xpc_dict(&[
            ("types", xpc_array(&types.iter().map(|t| xpc_string(t)).collect::<Vec<_>>())),
            ("data", data),
        ])
    }

    fn inline_image_entry(bytes: &[u8]) -> Vec<u8> {
        xpc_dict(&[("data", xpc_data(bytes))])
    }

    #[test]
    fn take_image_prefers_inline_raster_over_heic() {
        let jpeg = [0xff, 0xd8, 0xff, 0xe0, 0x01];
        let heic = [0x00, 0x01, 0x02, 0x03];
        let item = image_item_with(
            &["public.heic", "public.jpeg"],
            &[
                ("public.heic", inline_image_entry(&heic)),
                ("public.jpeg", inline_image_entry(&jpeg)),
            ],
        );
        let mut snapshot = snapshot_from_items(vec![item]);
        let (index, uti, bytes) = snapshot.take_image().expect("image");
        assert_eq!(index, 0);
        assert_eq!(uti, JPEG_UTI);
        assert_eq!(bytes, jpeg);
        let (_, next, _) = snapshot.take_image().expect("remaining HEIC");
        assert_eq!(next, HEIC_UTI, "taken representation is consumed");

        let list_order = image_item_with(
            &["public.heic", "public.png"],
            &[
                ("public.heic", inline_image_entry(&heic)),
                ("public.png", inline_image_entry(b"\x89PNG")),
            ],
        );
        let mut snapshot = snapshot_from_items(vec![list_order]);
        let (_, uti, bytes) = snapshot.take_image().expect("image");
        assert_eq!(uti, PNG_UTI);
        assert_eq!(bytes, b"\x89PNG");
    }

    #[test]
    fn take_image_ignores_promised_and_missing_entries() {
        let promised = image_item_with(
            &[HEIC_UTI],
            &[(HEIC_UTI, xpc_dict(&[("size", xpc_int64(1024))]))],
        );
        let empty = image_item_with(&[JPEG_UTI], &[(JPEG_UTI, xpc_dict(&[("data", xpc_data(&[]))]))]);
        let mut snapshot = snapshot_from_items(vec![promised, empty]);
        assert!(snapshot.take_image().is_none());
        assert!(snapshot.declares_image());
    }

    #[test]
    fn take_image_falls_back_to_webarchive_resource() {
        let jpeg = [0xff, 0xd8, 0xff, 0xe1, 0x02, 0x03];
        let mut resource = plist::Dictionary::new();
        resource.insert(
            "WebResourceMIMEType".into(),
            Value::String("image/jpeg".into()),
        );
        resource.insert("WebResourceData".into(), Value::Data(jpeg.to_vec()));
        let mut archive = plist::Dictionary::new();
        archive.insert(
            "WebSubresources".into(),
            Value::Array(vec![Value::Dictionary(resource)]),
        );
        let mut archive_bytes = Vec::new();
        Value::Dictionary(archive)
            .to_writer_binary(&mut archive_bytes)
            .expect("binary plist");
        let item = image_item_with(
            &["com.apple.webarchive"],
            &[("com.apple.webarchive", inline_image_entry(&archive_bytes))],
        );
        let mut snapshot = snapshot_from_items(vec![item]);
        let (index, uti, bytes) = snapshot.take_image().expect("archive image");
        assert_eq!(index, 0);
        assert_eq!(uti, JPEG_UTI);
        assert_eq!(bytes, jpeg);
    }

    #[test]
    fn inline_set_request_carries_one_concrete_uti_item() {
        let payload = b"%PDF-1.7".to_vec();
        let request = inline_set_request("com.adobe.pdf", payload.clone());
        let XPCObject::Dictionary(dict) = request else {
            panic!("SET request is a dictionary");
        };
        assert_eq!(dict.get("command"), Some(&XPCObject::String("SET".into())));
        assert_eq!(
            dict.get("pasteboardName"),
            Some(&XPCObject::String(GENERAL_PASTEBOARD.into()))
        );
        assert_eq!(dict.get("sourceMetadata"), Some(&XPCObject::Null));
        let Some(XPCObject::Array(items)) = dict.get("items") else {
            panic!("items array");
        };
        assert_eq!(items.len(), 1);
        let XPCObject::Dictionary(item) = &items[0] else {
            panic!("item dictionary");
        };
        assert_eq!(
            item.get("types"),
            Some(&XPCObject::Array(vec![XPCObject::String(
                "com.adobe.pdf".into()
            )]))
        );
        let Some(XPCObject::Dictionary(data)) = item.get("data") else {
            panic!("data dictionary");
        };
        let Some(XPCObject::Dictionary(datum)) = data.get("com.adobe.pdf") else {
            panic!("entry for the concrete UTI");
        };
        assert_eq!(datum.get("data"), Some(&XPCObject::Data(payload)));
        assert_eq!(data.len(), 1, "one representation only");
    }

    #[test]
    fn uti_for_extension_matches_case_insensitively_and_falls_back() {
        assert_eq!(uti_for_extension("PDF"), "com.adobe.pdf");
        assert_eq!(uti_for_extension("txt"), "public.plain-text");
        assert_eq!(uti_for_extension("mp4"), "public.mpeg-4");
        assert_eq!(uti_for_extension(""), "public.data");
        assert_eq!(uti_for_extension("unknown-ext"), "public.data");
    }

    #[test]
    fn reply_change_reads_metadata_from_set_reply() {
        let metadata = plist::Dictionary::from_iter([
            ("changeCount".to_owned(), Value::from(12i64)),
            ("nonce".to_owned(), Value::String("abc".into())),
        ]);
        let board = plist::Dictionary::from_iter([("metadata".to_owned(), Value::Dictionary(metadata))]);
        let reply = Value::Dictionary(plist::Dictionary::from_iter([(
            "pasteboard".to_owned(),
            Value::Dictionary(board),
        )]));
        let change = reply_change(&reply).expect("change");
        assert_eq!(change.count, 12);
        assert!(change.nonce.is_some());
        assert!(reply_change(&Value::from(1)).is_none());
        let empty_board = Value::Dictionary(plist::Dictionary::from_iter([(
            "pasteboard".to_owned(),
            Value::Dictionary(plist::Dictionary::new()),
        )]));
        assert!(reply_change(&empty_board).is_none());
    }

    #[test]
    fn take_video_requires_inline_movie_bytes_and_maps_extension() {
        let mp4 = [0x00, 0x00, 0x00, 0x18, b'f', b't', b'y', b'p'];
        let promised = image_item_with(
            &["public.mpeg-4", PHOTO_IDENTIFIER],
            &[("public.mpeg-4", xpc_dict(&[("size", xpc_int64(2048))]))],
        );
        let inline = image_item_with(
            &["public.mpeg-4", PHOTO_IDENTIFIER],
            &[("public.mpeg-4", inline_image_entry(&mp4))],
        );
        let mut snapshot = snapshot_from_items(vec![promised, inline]);
        assert!(snapshot.declares_video());
        let (index, uti, bytes) = snapshot.take_video().expect("video");
        assert_eq!(index, 1, "promised entries without bytes are skipped");
        assert_eq!(uti, "public.mpeg-4");
        assert_eq!(bytes, mp4);
        assert!(snapshot.take_video().is_none());
        assert_eq!(video_extension("public.mpeg-4"), "mp4");
        assert_eq!(video_extension("com.apple.quicktime-movie"), "mov");
        assert_eq!(video_extension("com.apple.m4v-video"), "m4v");
        assert_eq!(video_extension("public.unknown"), "bin");
        let mut no_video = snapshot_from_items(vec![image_item_with(
            &[JPEG_UTI],
            &[(JPEG_UTI, inline_image_entry(&[0xff, 0xd8, 0xff]))],
        )]);
        assert!(!no_video.declares_video());
        assert!(no_video.take_video().is_none());
    }

    #[test]
    fn permits_alternate_requires_declared_type_and_bounded_size() {
        let sized = |size: i64| {
            let item = image_item_with(
                &[HEIC_UTI, JPEG_UTI],
                &[
                    (HEIC_UTI, inline_image_entry(&[1, 2, 3])),
                    (JPEG_UTI, xpc_dict(&[("size", xpc_int64(size))])),
                ],
            );
            snapshot_from_items(vec![item]).item(0).expect("item").clone()
        };
        assert!(sized(MAX_ALTERNATE_IMAGE_BYTES as i64).permits_alternate(JPEG_UTI));
        assert!(!sized(MAX_ALTERNATE_IMAGE_BYTES as i64 + 1).permits_alternate(JPEG_UTI));
        assert!(sized(0).permits_alternate(JPEG_UTI));

        let unsized_item = image_item_with(
            &[HEIC_UTI, PNG_UTI],
            &[(PNG_UTI, xpc_dict(&[("isPromised", xpc_int64(1))]))],
        );
        let item = snapshot_from_items(vec![unsized_item]).item(0).expect("item").clone();
        assert!(item.permits_alternate(PNG_UTI));
        assert!(!item.permits_alternate(JPEG_UTI), "undeclared type");
    }

    #[test]
    fn alternate_signatures_accept_only_fresh_encodes() {
        let png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR0123456789abcdefg";
        assert!(looks_like_alternate(PNG_UTI, png));
        assert!(!looks_like_alternate(PNG_UTI, &png[..32]));
        assert!(!looks_like_alternate(PNG_UTI, b"\x89PNG\r\n\x1a\n"));
        assert!(looks_like_alternate(JPEG_UTI, b"\xff\xd8\xff\xe0"));
        assert!(!looks_like_alternate(JPEG_UTI, b"\xff\xd8"));
        assert!(!looks_like_alternate(JPEG_UTI, b"\xff\xd8\xff"));
        assert!(!looks_like_alternate(HEIC_UTI, b"\xff\xd8\xff\xe0"));
    }

    #[test]
    fn resolve_request_targets_one_item_and_type() {
        let request = resolve_request(2, JPEG_UTI);
        let dict = request.as_dictionary().expect("dictionary");
        assert_eq!(dict.get("command").and_then(XPCObject::as_string), Some("RESOLVE"));
        assert_eq!(
            dict.get("pasteboardName").and_then(XPCObject::as_string),
            Some("general")
        );
        assert!(matches!(dict.get("itemIndex"), Some(XPCObject::Int64(2))));
        assert_eq!(dict.get("type").and_then(XPCObject::as_string), Some(JPEG_UTI));
    }

    fn data_reply(command: &str, data: Option<&[u8]>) -> Vec<u8> {
        let mut fields = vec![("command", xpc_string(command))];
        if let Some(data) = data {
            fields.push(("data", xpc_data(data)));
        }
        xpc_body(xpc_dict(&fields))
    }

    #[tokio::test]
    async fn resolve_image_accepts_data_reply() {
        let jpeg = b"\xff\xd8\xff\xe0ada";
        let body = data_reply("DATA", Some(jpeg));
        let mut stream = spawn_peer(reply_stream(&body, 8));
        let bytes = resolve_image(&mut stream, 1, JPEG_UTI).await.expect("resolve");
        assert_eq!(bytes, jpeg);
    }

    #[tokio::test]
    async fn resolve_image_rejects_wrong_command_or_bad_payload() {
        let wrong = data_reply("PULL_REPLY", Some(b"abc"));
        let mut stream = spawn_peer(reply_stream(&wrong, 64));
        assert_eq!(
            resolve_image(&mut stream, 0, JPEG_UTI).await,
            Err(PasteError::InvalidReply)
        );

        let missing = data_reply("DATA", None);
        let mut stream = spawn_peer(reply_stream(&missing, 64));
        assert_eq!(
            resolve_image(&mut stream, 0, JPEG_UTI).await,
            Err(PasteError::DataUnavailable)
        );

        let empty = data_reply("DATA", Some(&[]));
        let mut stream = spawn_peer(reply_stream(&empty, 64));
        assert_eq!(
            resolve_image(&mut stream, 0, JPEG_UTI).await,
            Err(PasteError::DataUnavailable)
        );
    }

    #[tokio::test]
    async fn resolve_image_rejects_payload_over_alternate_cap() {
        let oversize = vec![0u8; MAX_ALTERNATE_IMAGE_BYTES + 1];
        let body = data_reply("DATA", Some(&oversize));
        let mut stream = spawn_peer(reply_stream(&body, FRAME_BYTES));
        assert_eq!(
            resolve_image(&mut stream, 0, JPEG_UTI).await,
            Err(PasteError::TooLarge)
        );
    }

    #[tokio::test]
    async fn file_sink_digest_matches_written_bytes() {
        let path = std::env::temp_dir().join(format!(
            "ifluent-file-sink-{}.bin",
            std::process::id()
        ));
        let file = std::fs::File::create(&path).expect("create temp sink");
        let mut sink = FileSink::new(file);
        sink.write_all(b"halo ").await.expect("write first");
        let partial = sink.digest();
        sink.write_all(b"dunia").await.expect("write second");
        let full = sink.digest();
        sink.sync_all().expect("sync");

        let mut expected = Sha256::new();
        expected.update(b"halo ");
        assert_eq!(partial, <[u8; 32]>::from(expected.clone().finalize()));
        expected.update(b"dunia");
        assert_eq!(full, <[u8; 32]>::from(expected.finalize()));
        assert_eq!(std::fs::read(&path).expect("read temp sink"), b"halo dunia");
        let _ = std::fs::remove_file(&path);
    }
}
