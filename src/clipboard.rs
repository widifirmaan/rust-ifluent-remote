//! Two-way text and file clipboard bridge between the Windows clipboard and
//! the iPhone general pasteboard.
//!
//! Device -> PC follows the pasteboard promise protocol in [`crate::pasteboard`]
//! (wire facts from CopiaGo `crates/copiago-device/src/pasteboard/`):
//! - polling is `PULL allPromised`; the first snapshot is a baseline, not a change;
//! - Files copies arrive as descriptor offers (`FPItem.File` / `FINode.File`),
//!   described with `thresholdData(256 KiB)`, then streamed out of a dedicated
//!   `PULL thresholdData` connection with the offer's change ID rechecked before
//!   and after the transfer;
//! - text uses the `promiseSecondary` fast path for primary-plain-text copies and
//!   the threshold path for secondary plain-text representations, bounded by a
//!   15 s deadline;
//! - `public.file-url` copies without a descriptor fall back to the CoreDevice
//!   file service `Temporary` domain, the only tree it can read;
//! - Universal Clipboard (remote) refusals are reported once per state.
//!
//! PC -> device publishes a single host CF_HDROP file up to 32 MiB as one
//! item carrying the bytes inline under its concrete UTI (`com.adobe.pdf`,
//! `public.plain-text`, ...), the shape CopiaGo uses for Files manual paste.
//! iOS names the pasted file from the UTI display name (CopiaGo README: "iOS
//! may rename it"); the original filename is not preserved by the pasteboard.
//! CoreDevice only exposes the Temporary file service domain, so Files cannot
//! paste a `public.file-url` pointing at a staged file, and AFC writes under
//! `/var/mobile/Media/Downloads` are invisible to Files. Larger files, multiple
//! files and unknown UTIs (`public.data`) are rejected with a notice instead of
//! pretending to sync. Device -> PC still streams files up to 1 GiB, verifies
//! integrity, reports progress, and honours the cancel token.

use std::ffi::OsStr;
use std::fs;
use std::io::Read;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use idevice::core_device::PasteboardServiceClient;
use idevice::xpc::XPCObject;
use idevice::{ReadWrite, RemoteXpcClient};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc::UnboundedSender, watch};
use tokio::task::JoinHandle;

use crate::device::Session;
use crate::files::{self, Domain, FileService, Transfer};
use crate::pasteboard::{
    decode_text, describe_file, extension_for, fallback_name, fetch_file, file_content_type,
    file_offer_count, hex_encode, inline_set_request, looks_like_alternate, parse_file_url,
    primary_is_webarchive, pull, reply_change, resolve_image, safe_name, secondary_text_target,
    uti_for_extension, video_extension, FileOffer, FileSink, PasteError, PasteboardChange,
    PullPolicy, Snapshot, TextTarget, DESCRIPTION_BYTES, GENERAL_PASTEBOARD, HEIC_UTI, JPEG_UTI,
    MAX_RETRY_BYTES, MAX_TEXT_BYTES, PNG_UTI,
};
use crate::win;

const HOST_POLL: Duration = Duration::from_millis(350);
const DEVICE_POLL: Duration = Duration::from_millis(700);
const SET_TIMEOUT: Duration = Duration::from_secs(5);
/// Bound for the post-SET listing plus optional read-back pull.
const VERIFY_TIMEOUT: Duration = Duration::from_secs(25);
const ECHO_WINDOW: Duration = Duration::from_secs(3);
const TEXT_DEADLINE: Duration = Duration::from_secs(15);
// HEIC alternate resolution budgets (CopiaGo `pasteboard/content.rs`).
const ALTERNATE_TIMEOUT: Duration = Duration::from_secs(12);
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(8);
const HEIC_ALTERNATIVES: [&str; 2] = [JPEG_UTI, PNG_UTI];
/// Largest file delivered inline on the pasteboard for Files manual paste
/// (CopiaGo `MAX_OUTBOUND_BYTES`).
const INLINE_PASTE_LIMIT: u64 = 32 * 1024 * 1024;
/// Payloads up to this size are read back and hashed after the inline SET;
/// larger ones are verified by listing type only (CopiaGo `rsd/outbound.rs`).
const INLINE_READBACK_LIMIT: u64 = 1024 * 1024;

const PASTEBOARD_SERVICE: &str = "com.apple.coredevice.pasteboardservice";
const INCOMING_PREFIX: &str = "incoming-";

/// Control signals the clipboard loops send back to the engine. Both carry the
/// session generation they were started for, so a stale task cannot tear down
/// a newer session.
#[derive(Debug, Clone)]
pub enum ClipboardSignal {
    /// The iDevice tunnel adapter closed; the session must be rebuilt.
    SessionLost { generation: u64 },
}

/// Events forwarded to the UI as `clipboard` payloads.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClipboardEvent {
    Progress {
        direction: &'static str,
        phase: &'static str,
        /// Always "data": text and inline file SET complete in one step,
        /// device downloads stream their bytes directly.
        stage: &'static str,
        done: u64,
        total: u64,
        /// Percentage 0..=100 of bytes confirmed moved so far.
        pct: u8,
    },
    Synced {
        direction: &'static str,
        kind: &'static str,
        bytes: u64,
    },
    Notice {
        kind: &'static str,
        message: String,
    },
}

fn progress_pct(done: u64, total: u64) -> u8 {
    if total == 0 {
        return 0;
    }
    ((done.min(total) as f64 / total as f64) * 100.0).round() as u8
}

/// SHA-256 fingerprint of a clipboard text payload.
pub fn fingerprint(text: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    hasher.finalize().into()
}

/// SHA-256 fingerprint of a pasteboard change ID so the device loop can skip a
/// listing produced by this app's own `SET`.
pub fn change_fingerprint(change: &PasteboardChange) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(change.count.to_le_bytes());
    if let Some(nonce) = &change.nonce {
        hasher.update((nonce.len() as u64).to_le_bytes());
        hasher.update(nonce);
    }
    hasher.finalize().into()
}

/// Canonical device path for echo fingerprints: iOS reports some files as
/// `/private/var/...` and others as `/var/...`; both name the same file.
pub fn device_path_key(path: &str) -> &str {
    match path.strip_prefix("/private/") {
        Some(rest) if !rest.is_empty() => &path["/private".len()..],
        _ => path,
    }
}

/// SHA-256 fingerprint of a clipboard file list, order-sensitive and
/// independent of separator formatting (UTF-16 units plus a NUL terminator).
pub fn files_fingerprint(paths: &[PathBuf]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update((paths.len() as u64).to_le_bytes());
    for path in paths {
        for unit in path.as_os_str().encode_wide() {
            hasher.update(unit.to_ne_bytes());
        }
        hasher.update(0u16.to_ne_bytes());
    }
    hasher.finalize().into()
}

/// Short-lived set of fingerprints that must not bounce back to their source.
#[derive(Default)]
pub struct EchoSet {
    entries: Vec<([u8; 32], Instant)>,
}

impl EchoSet {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&mut self, fp: [u8; 32], now: Instant) {
        self.prune(now);
        self.entries.push((fp, now));
    }

    pub fn contains(&mut self, fp: &[u8; 32], now: Instant) -> bool {
        self.prune(now);
        self.entries.iter().any(|(h, _)| h == fp)
    }

    fn prune(&mut self, now: Instant) {
        self.entries
            .retain(|(_, at)| now.saturating_duration_since(*at) < ECHO_WINDOW);
    }
}

/// Monotonic cancel epoch. Each transfer snapshots the epoch when it starts;
/// pressing cancel bumps it, so a cancel pressed while idle never affects the
/// next transfer and a cancel pressed mid-transfer stops every active one.
#[derive(Default)]
pub struct CancelToken {
    epoch: AtomicU64,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn snapshot(&self) -> u64 {
        self.epoch.load(Ordering::Relaxed)
    }

    pub fn cancel(&self) {
        self.epoch.fetch_add(1, Ordering::Relaxed);
    }

    pub fn cancelled(&self, snapshot: u64) -> bool {
        self.epoch.load(Ordering::Relaxed) != snapshot
    }
}

const NOTICE_HOST_OTHER: &str =
    "Clipboard PC bukan teks atau file (gambar atau format lain). Sinkronisasi mendukung teks dan file.";
const NOTICE_HOST_FILES_EMPTY: &str =
    "Clipboard PC berisi CF_HDROP tetapi tidak ada path file yang bisa dibaca. Salin ulang file.";
const NOTICE_HOST_FILES_UNSUPPORTED: &str =
    "Clipboard PC berisi folder atau path yang bukan file biasa. Sinkronisasi file hanya mendukung file.";
const NOTICE_HOST_FILE_TOO_LARGE: &str =
    "File di clipboard PC melebihi batas paste manual Files (32 MB). Salin satu file berukuran ≤ 32 MB.";
const NOTICE_HOST_FILES_MULTIPLE: &str =
    "Clipboard PC berisi beberapa file. Paste manual di Files hanya mendukung satu file per kali.";
const NOTICE_HOST_FILE_UNKNOWN_TYPE: &str =
    "Jenis file ini tidak dikenali iOS sebagai dokumen, jadi Files tidak menampilkan menu Paste. Gunakan ekstensi yang dikenali (mis. PDF, TXT, DOCX, ZIP).";
const NOTICE_HOST_FILE_EMPTY: &str =
    "File di clipboard PC kosong (0 byte), tidak ada isi yang bisa di-paste.";
const NOTICE_HOST_SET_FAILED: &str =
    "File gagal dipasang di clipboard iPhone: ";
const NOTICE_HOST_VERIFY_FAILED: &str =
    "File sudah dikirim ke clipboard iPhone, tetapi verifikasi gagal: ";
const NOTICE_HOST_WRITE_FAILED: &str =
    "Windows menolak penulisan clipboard (sedang dipakai aplikasi lain). Salin ulang di iPhone untuk mencoba lagi.";
const NOTICE_DEVICE_REMOTE: &str =
    "Clipboard iPhone berisi salinan Universal Clipboard dari perangkat Apple lain. CoreDevice menolak membacanya sampai kamu menyalin ulang di iPhone.";
const NOTICE_DEVICE_LOCKED: &str =
    "Clipboard iPhone tidak bisa dibaca (terkunci atau layanan pasteboard sibuk). Akan dicoba lagi saat berubah.";
const NOTICE_DEVICE_OTHER: &str =
    "Clipboard iPhone bukan teks atau file (gambar atau format lain). Sinkronisasi mendukung teks dan file.";
const NOTICE_DEVICE_FILE_MULTIPLE: &str =
    "Clipboard iPhone berisi beberapa file sekaligus. Salin satu file per kali agar bisa diambil.";
const NOTICE_DEVICE_FILES_TOO_LARGE: &str =
    "File di clipboard iPhone melebihi batas 1 GB. Sinkronisasi dibatalkan.";
const NOTICE_DEVICE_FILE_OUTSIDE: &str =
    "File di clipboard iPhone tidak bisa diambil: CoreDevice hanya mengizinkan akses ke folder Temporary, sedangkan file dari Files/iCloud/aplikasi lain berada di luar folder itu.";
const NOTICE_DEVICE_FILE_MISSING: &str =
    "Data file di clipboard iPhone tidak tersedia lagi. Salin ulang file di iPhone untuk mencoba lagi.";
const NOTICE_DEVICE_FILE_UNSUPPORTED: &str =
    "File di clipboard iPhone memakai bentuk payload yang belum didukung (bukan data inline).";
const NOTICE_DEVICE_FILE_ERROR: &str = "Gagal mengambil file dari clipboard iPhone.";
const NOTICE_HOST_TEXT_TOO_LARGE: &str =
    "Teks di clipboard PC melebihi batas 64 MB. Salin teks yang lebih pendek.";
const NOTICE_DEVICE_IMAGE_MISSING: &str =
    "Gambar di clipboard iPhone tidak tersedia lagi. Salin ulang gambar di iPhone untuk mencoba lagi.";
const NOTICE_DEVICE_VIDEO_MISSING: &str = "Video di clipboard iPhone tidak tersedia lagi. Salin ulang video di iPhone untuk mencoba lagi.";
const NOTICE_DEVICE_TEXT_MISSING: &str =
    "Teks di clipboard iPhone tidak tersedia lagi. Salin ulang teks di iPhone untuk mencoba lagi.";
const NOTICE_DEVICE_TEXT_INVALID: &str =
    "Teks di clipboard iPhone tidak bisa dibaca sebagai teks UTF-8.";
const NOTICE_DEVICE_TEXT_TOO_LARGE: &str =
    "Teks di clipboard iPhone melebihi batas 64 MB.";
const NOTICE_CANCELLED: &str = "Sinkronisasi clipboard dibatalkan.";

pub struct ClipboardHandle {
    stop: watch::Sender<bool>,
    cancel: Arc<CancelToken>,
    task: JoinHandle<()>,
}

impl ClipboardHandle {
    /// Cancels any running file transfer between chunks.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Stops both poll loops and waits for them to release their connections.
    /// A task still blocked after two seconds (e.g. a dead tunnel during
    /// cleanup) is aborted so it cannot outlive the session it belongs to.
    pub async fn stop(self) {
        let _ = self.stop.send(true);
        let mut task = self.task;
        if tokio::time::timeout(Duration::from_secs(2), &mut task).await.is_err() {
            task.abort();
            let _ = task.await;
        }
    }
}

/// Generation-tagged clipboard event sink. Events from an older session are
/// dropped by the engine, so a task that outlives its session can never touch
/// the next one.
#[derive(Clone)]
struct EventSink {
    tx: UnboundedSender<(u64, ClipboardEvent)>,
    generation: u64,
}

impl EventSink {
    fn send(&self, event: ClipboardEvent) {
        let _ = self.tx.send((self.generation, event));
    }
}

/// Starts the two-way text and file bridge on a cloned session. The returned
/// handle must be stopped before the session is torn down. `generation`
/// identifies the session for [`ClipboardSignal`]s and event tagging.
pub fn start(
    session: Session,
    clipboard_dir: PathBuf,
    events: UnboundedSender<(u64, ClipboardEvent)>,
    generation: u64,
    signals: UnboundedSender<ClipboardSignal>,
) -> ClipboardHandle {
    let (stop_tx, stop_rx) = watch::channel(false);
    let cancel = Arc::new(CancelToken::new());
    let host_sent = Arc::new(Mutex::new(EchoSet::new()));
    let device_applied = Arc::new(Mutex::new(EchoSet::new()));
    let events = EventSink {
        tx: events,
        generation,
    };
    let task = tokio::spawn(run(
        session,
        clipboard_dir,
        events,
        stop_rx,
        host_sent,
        device_applied,
        cancel.clone(),
        signals,
    ));
    ClipboardHandle {
        stop: stop_tx,
        cancel,
        task,
    }
}

#[allow(clippy::too_many_arguments)]
async fn run(
    session: Session,
    clipboard_dir: PathBuf,
    events: EventSink,
    stop: watch::Receiver<bool>,
    host_sent: Arc<Mutex<EchoSet>>,
    device_applied: Arc<Mutex<EchoSet>>,
    cancel: Arc<CancelToken>,
    signals: UnboundedSender<ClipboardSignal>,
) {
    tokio::join!(
        host_loop(
            session.clone(),
            events.clone(),
            stop.clone(),
            host_sent.clone(),
            device_applied.clone(),
            cancel.clone(),
        ),
        device_loop(
            session,
            clipboard_dir,
            events,
            stop,
            device_applied,
            host_sent,
            cancel,
            signals,
        )
    );
}

fn echo_contains(set: &Arc<Mutex<EchoSet>>, fp: &[u8; 32]) -> bool {
    set.lock()
        .map(|mut s| s.contains(fp, Instant::now()))
        .unwrap_or(false)
}

fn echo_record(set: &Arc<Mutex<EchoSet>>, fp: [u8; 32]) {
    if let Ok(mut s) = set.lock() {
        s.record(fp, Instant::now());
    }
}

async fn host_loop(
    session: Session,
    events: EventSink,
    mut stop: watch::Receiver<bool>,
    host_sent: Arc<Mutex<EchoSet>>,
    device_applied: Arc<Mutex<EchoSet>>,
    cancel: Arc<CancelToken>,
) {
    let mut last_seq = win::clipboard_sequence();
    let mut last_notice_seq = last_seq;
    let mut ticker = tokio::time::interval(HOST_POLL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await;

    loop {
        tokio::select! {
            _ = stop.changed() => break,
            _ = ticker.tick() => {}
        }
        let seq = win::clipboard_sequence();
        if seq == last_seq {
            continue;
        }
        if win::clipboard_has_files() {
            let Some(paths) = win::clipboard_read_files() else {
                // CF_HDROP advertised but the clipboard is held open: retry.
                if win::clipboard_has_files() {
                    continue;
                }
                last_seq = seq;
                notice_once(&events, &mut last_notice_seq, seq, "non_text_unsupported", NOTICE_HOST_OTHER);
                continue;
            };
            last_seq = seq;
            if paths.is_empty() {
                notice_once(&events, &mut last_notice_seq, seq, "host_file_error", NOTICE_HOST_FILES_EMPTY);
                continue;
            }
            let fp = files_fingerprint(&paths);
            if echo_contains(&device_applied, &fp) {
                continue;
            }
            handle_host_files(&session, &paths, &events, &stop, &host_sent, &cancel).await;
            continue;
        }
        let text = match win::clipboard_read_text_limited(MAX_TEXT_BYTES as usize) {
            Some(win::ClipboardText::Text(text)) => text,
            Some(win::ClipboardText::TooLarge) => {
                last_seq = seq;
                notice_once(
                    &events,
                    &mut last_notice_seq,
                    seq,
                    "host_text_too_large",
                    NOTICE_HOST_TEXT_TOO_LARGE,
                );
                continue;
            }
            None => {
                // Text is advertised but unreadable: another process holds the
                // clipboard open, so keep last_seq and retry on the next tick.
                if win::clipboard_has_text() {
                    continue;
                }
                last_seq = seq;
                notice_once(&events, &mut last_notice_seq, seq, "non_text_unsupported", NOTICE_HOST_OTHER);
                continue;
            }
        };
        last_seq = seq;
        if text.is_empty() {
            continue;
        }
        let fp = fingerprint(&text);
        if echo_contains(&device_applied, &fp) {
            continue;
        }
        let bytes = text.len() as u64;
        events.send(ClipboardEvent::Progress {
            direction: "host_to_device",
            phase: "start",
            stage: "data",
            done: 0,
            total: bytes,
            pct: 0,
        });
        let result = tokio::select! {
            _ = stop.changed() => break,
            res = tokio::time::timeout(SET_TIMEOUT, send_to_device(&session, &text)) => res,
        };
        // The copy is on its way even if the SET_REPLY is slow; remember the
        // fingerprint so the device loop does not echo it back.
        echo_record(&host_sent, fp);
        match result {
            Ok(Ok(())) => {
                events.send(ClipboardEvent::Progress {
                    direction: "host_to_device",
                    phase: "done",
                    stage: "data",
                    done: bytes,
                    total: bytes,
                    pct: 100,
                });
                events.send(ClipboardEvent::Synced {
                    direction: "host_to_device",
                    kind: "text",
                    bytes,
                });
                tracing::debug!("clipboard text -> device ({bytes} B)");
            }
            Ok(Err(e)) => {
                events.send(ClipboardEvent::Progress {
                    direction: "host_to_device",
                    phase: "error",
                    stage: "data",
                    done: 0,
                    total: bytes,
                    pct: 0,
                });
                tracing::debug!("clipboard set_text failed: {e}");
            }
            Err(_) => {
                events.send(ClipboardEvent::Progress {
                    direction: "host_to_device",
                    phase: "done",
                    stage: "data",
                    done: bytes,
                    total: bytes,
                    pct: 100,
                });
                tracing::debug!("clipboard set_text reply timeout ({bytes} B); treated as sent");
            }
        }
    }
}

fn notice_once(
    events: &EventSink,
    last_notice_seq: &mut u32,
    seq: u32,
    kind: &'static str,
    message: &str,
) {
    if *last_notice_seq != seq {
        *last_notice_seq = seq;
        events.send(ClipboardEvent::Notice {
            kind,
            message: message.to_string(),
        });
    }
}

async fn handle_host_files(
    session: &Session,
    paths: &[PathBuf],
    events: &EventSink,
    stop: &watch::Receiver<bool>,
    host_sent: &Arc<Mutex<EchoSet>>,
    cancel: &Arc<CancelToken>,
) {
    if paths.len() > 1 {
        emit_host_error(events, 0, 0, "host_file_multiple", NOTICE_HOST_FILES_MULTIPLE.into());
        return;
    }
    let Some(path) = paths.first() else {
        emit_host_error(events, 0, 0, "host_file_error", NOTICE_HOST_FILES_EMPTY.into());
        return;
    };
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) => {
            emit_host_error(
                events,
                0,
                0,
                "host_file_error",
                format!("File {} tidak bisa dibaca: {error}", path.display()),
            );
            return;
        }
    };
    if !meta.is_file() {
        emit_host_error(events, 0, 0, "host_file_error", NOTICE_HOST_FILES_UNSUPPORTED.into());
        return;
    }
    let size = meta.len();
    if size == 0 {
        emit_host_error(events, 0, 0, "host_file_empty", NOTICE_HOST_FILE_EMPTY.into());
        return;
    }
    if size > INLINE_PASTE_LIMIT {
        emit_host_error(events, 0, size, "host_file_too_large", NOTICE_HOST_FILE_TOO_LARGE.into());
        return;
    }
    let extension = path.extension().and_then(OsStr::to_str).unwrap_or_default();
    let uti = uti_for_extension(extension);
    if uti == "public.data" {
        emit_host_error(events, 0, size, "host_file_unknown_type", NOTICE_HOST_FILE_UNKNOWN_TYPE.into());
        return;
    }
    events.send(ClipboardEvent::Progress {
        direction: "host_to_device",
        phase: "start",
        stage: "data",
        done: 0,
        total: size,
        pct: 0,
    });
    handle_host_file_inline(
        session,
        path,
        size,
        uti,
        events,
        stop,
        host_sent,
        cancel,
        cancel.snapshot(),
    )
    .await;
}

/// Delivers one small host file as a single concrete-UTI pasteboard item
/// carrying the bytes inline, the shape CopiaGo uses for Files manual paste.
/// After `SET` the pasteboard is listed and, for payloads up to 1 MiB, read
/// back and hashed (CopiaGo `rsd/outbound.rs::send_file`).
#[allow(clippy::too_many_arguments)]
async fn handle_host_file_inline(
    session: &Session,
    path: &Path,
    size: u64,
    uti: &'static str,
    events: &EventSink,
    stop: &watch::Receiver<bool>,
    host_sent: &Arc<Mutex<EchoSet>>,
    cancel: &CancelToken,
    snap: u64,
) {
    if cancel.cancelled(snap) || *stop.borrow() {
        emit_cancelled(events, "host_to_device", 0, size);
        return;
    }
    let bytes = match read_host_file_snapshot(path, size) {
        Ok(bytes) => bytes,
        Err(message) => {
            emit_host_error(events, 0, size, "host_file_error", message);
            return;
        }
    };
    let digest: [u8; 32] = Sha256::digest(&bytes).into();
    let request = inline_set_request(uti, bytes);
    let set = tokio::select! {
        _ = wait_stop(stop) => None,
        res = tokio::time::timeout(SET_TIMEOUT, set_inline(session, request)) => Some(res),
    };
    let accepted = match set {
        None => {
            emit_cancelled(events, "host_to_device", 0, size);
            return;
        }
        Some(Ok(Ok(change))) => change,
        Some(Ok(Err(error))) => {
            emit_host_error(
                events,
                0,
                size,
                "host_file_error",
                format!("{NOTICE_HOST_SET_FAILED}{error}"),
            );
            return;
        }
        Some(Err(_)) => {
            emit_host_error(
                events,
                0,
                size,
                "host_file_error",
                format!("{NOTICE_HOST_SET_FAILED}timeout"),
            );
            return;
        }
    };
    // The bytes are already on the iPhone pasteboard; remember its change ID
    // so the device loop never pulls them back even if verification fails.
    if let Some(change) = &accepted {
        echo_record(host_sent, change_fingerprint(change));
    }
    let verified = tokio::select! {
        _ = wait_stop(stop) => None,
        res = tokio::time::timeout(
            VERIFY_TIMEOUT,
            verify_inline(session, uti, size, digest, accepted.clone()),
        ) => Some(res),
    };
    match verified {
        None => emit_cancelled(events, "host_to_device", 0, size),
        Some(Ok(Ok(change))) => {
            if let Some(change) = change {
                echo_record(host_sent, change_fingerprint(&change));
            }
            events.send(ClipboardEvent::Progress {
                direction: "host_to_device",
                phase: "done",
                stage: "data",
                done: size,
                total: size,
                pct: 100,
            });
            events.send(ClipboardEvent::Synced {
                direction: "host_to_device",
                kind: "file",
                bytes: size,
            });
            tracing::debug!(
                "clipboard file -> device inline: {} ({size} B, uti {uti}, sha256 {}, readback={})",
                path.display(),
                hex_encode(&digest),
                size <= INLINE_READBACK_LIMIT
            );
        }
        Some(Ok(Err(error))) => {
            emit_host_error(
                events,
                size,
                size,
                "host_file_verify_failed",
                format!("{NOTICE_HOST_VERIFY_FAILED}{error}"),
            );
        }
        Some(Err(_)) => {
            emit_host_error(
                events,
                size,
                size,
                "host_file_verify_failed",
                format!("{NOTICE_HOST_VERIFY_FAILED}timeout"),
            );
        }
    }
}

/// Reads an inline host file as a bounded snapshot of `expected` bytes. The
/// read stops at `expected + 1` so a file that grows after the metadata check
/// is rejected without loading the extra bytes into memory.
fn read_host_file_snapshot(path: &Path, expected: u64) -> Result<Vec<u8>, String> {
    let mut file = fs::File::open(path)
        .map_err(|e| format!("File {} tidak bisa dibaca: {e}", path.display()))?;
    let mut bytes = Vec::with_capacity(expected.min(INLINE_PASTE_LIMIT) as usize);
    file.by_ref()
        .take(expected.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| format!("File {} tidak bisa dibaca: {e}", path.display()))?;
    if bytes.len() as u64 != expected {
        return Err(format!("File {} berubah saat dibaca.", path.display()));
    }
    Ok(bytes)
}

async fn set_inline(
    session: &Session,
    request: XPCObject,
) -> Result<Option<PasteboardChange>, String> {
    let mut client = open_raw_pasteboard(session).await?;
    client
        .send_object(request, true)
        .await
        .map_err(|e| format!("pasteboard SET file: {e}"))?;
    let reply = client
        .recv()
        .await
        .map_err(|e| format!("pasteboard SET_REPLY file: {e}"))?;
    Ok(reply_change(&reply))
}

/// Confirms that the pasteboard now holds exactly the one concrete UTI that
/// was sent, that nobody replaced it meanwhile, and for small payloads that
/// the read-back bytes hash to the source SHA-256.
async fn verify_inline(
    session: &Session,
    uti: &str,
    expected_len: u64,
    digest: [u8; 32],
    accepted: Option<PasteboardChange>,
) -> Result<Option<PasteboardChange>, String> {
    let listing = pull_policy(session, PullPolicy::AllPromised)
        .await
        .map_err(|e| format!("daftar pasteboard: {e}"))?;
    if listing.remote {
        return Err("pasteboard dipegang Universal Clipboard.".into());
    }
    if matches!(
        (accepted.as_ref(), listing.change.as_ref()),
        (Some(a), Some(b)) if a != b
    ) {
        return Err("pasteboard iPhone berubah sebelum verifikasi selesai.".into());
    }
    if !listing.types().eq([uti]) {
        return Err("tipe pasteboard setelah SET tidak sesuai.".into());
    }
    if expected_len <= INLINE_READBACK_LIMIT {
        let mut snapshot = pull_policy(session, PullPolicy::PromiseSecondary)
            .await
            .map_err(|e| format!("baca ulang: {e}"))?;
        if listing.has_different_change(&snapshot) {
            return Err("pasteboard iPhone berubah sebelum verifikasi selesai.".into());
        }
        let data = snapshot
            .take_entry(uti)
            .and_then(|mut entry| entry.remove("data"))
            .and_then(plist::Value::into_data);
        let matched = data.as_ref().is_some_and(|bytes| {
            bytes.len() as u64 == expected_len
                && <[u8; 32]>::from(Sha256::digest(bytes)) == digest
        });
        if !matched {
            return Err("isi pasteboard tidak cocok dengan file sumber.".into());
        }
    }
    Ok(accepted.or(listing.change))
}

async fn wait_stop(stop: &watch::Receiver<bool>) {
    let mut rx = stop.clone();
    while !*rx.borrow() {
        if rx.changed().await.is_err() {
            return;
        }
    }
}

fn emit_host_error(
    events: &EventSink,
    done: u64,
    total: u64,
    kind: &'static str,
    message: String,
) {
    events.send(ClipboardEvent::Progress {
        direction: "host_to_device",
        phase: "error",
        stage: "data",
        done,
        total,
        pct: progress_pct(done, total),
    });
    tracing::debug!("clipboard host file failed: {message}");
    events.send(ClipboardEvent::Notice { kind, message });
}

fn emit_cancelled(
    events: &EventSink,
    direction: &'static str,
    done: u64,
    total: u64,
) {
    events.send(ClipboardEvent::Progress {
        direction,
        phase: "cancelled",
        stage: "data",
        done,
        total,
        pct: progress_pct(done, total),
    });
    tracing::debug!("clipboard sync cancelled ({direction}) at {done}/{total} B");
    events.send(ClipboardEvent::Notice {
        kind: "cancelled",
        message: NOTICE_CANCELLED.into(),
    });
}

/// Opens a dedicated pasteboard connection on the tunnel adapter. A fresh
/// stream per request keeps a slow reply from blocking the next request.
async fn open_pasteboard(
    session: &Session,
) -> Result<PasteboardServiceClient<Box<dyn ReadWrite>>, String> {
    let port = session
        .service_port(PASTEBOARD_SERVICE)
        .ok_or_else(|| format!("Layanan {PASTEBOARD_SERVICE} tidak diiklankan iPhone."))?;
    let mut adapter = session.adapter.clone();
    let stream = adapter
        .connect(port)
        .await
        .map_err(|e| format!("pasteboard stream: {e}"))?;
    let boxed: Box<dyn ReadWrite> = Box::new(stream);
    let client =
        <PasteboardServiceClient<Box<dyn ReadWrite>> as idevice::RsdService>::from_stream(boxed)
            .await
            .map_err(|e| format!("pasteboard handshake: {e}"))?;
    Ok(client)
}

async fn open_raw_pasteboard(
    session: &Session,
) -> Result<RemoteXpcClient<Box<dyn ReadWrite>>, String> {
    let port = session
        .service_port(PASTEBOARD_SERVICE)
        .ok_or_else(|| format!("Layanan {PASTEBOARD_SERVICE} tidak diiklankan iPhone."))?;
    let mut adapter = session.adapter.clone();
    let stream = adapter
        .connect(port)
        .await
        .map_err(|e| format!("pasteboard stream: {e}"))?;
    let boxed: Box<dyn ReadWrite> = Box::new(stream);
    let mut client = RemoteXpcClient::new(boxed)
        .await
        .map_err(|e| format!("pasteboard handshake: {e}"))?;
    client
        .do_handshake()
        .await
        .map_err(|e| format!("pasteboard handshake: {e}"))?;
    Ok(client)
}

async fn send_to_device(session: &Session, text: &str) -> Result<(), String> {
    let mut client = open_pasteboard(session).await?;
    client
        .set_text(text, GENERAL_PASTEBOARD)
        .await
        .map_err(|e| format!("pasteboard set: {e}"))
}

// ---- device side ----------------------------------------------------------

/// Identity of a device pasteboard state. The phone supplies
/// `(nonce, changeCount)`; when a listing omits it, a digest of the item list
/// stands in. Remote listings carry no identity.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ChangeKey {
    Change(PasteboardChange),
    Signature([u8; 32]),
}

impl ChangeKey {
    fn of(snapshot: &Snapshot) -> Option<Self> {
        if snapshot.remote {
            return None;
        }
        if let Some(change) = snapshot.change.clone() {
            return Some(Self::Change(change));
        }
        (snapshot.item_count() > 0).then(|| Self::Signature(snapshot.signature()))
    }
}

fn resolved_key(snapshot: &Snapshot) -> Option<ChangeKey> {
    if snapshot.remote {
        return None;
    }
    snapshot.change.clone().map(ChangeKey::Change)
}

enum DeviceResult {
    /// Work finished; `at` marks the change that was consumed, or the listing
    /// key is marked when absent.
    Synced { at: Option<ChangeKey> },
    /// Nothing to publish, but the listing is consumed so it is not re-read.
    Skip,
    /// The listing is not consumed; the next poll retries it.
    Retry,
    /// The pasteboard is held by Universal Clipboard.
    Remote,
    Notice { kind: &'static str, message: String },
}

fn with_at(result: DeviceResult, at: Option<ChangeKey>) -> DeviceResult {
    match result {
        DeviceResult::Synced { at: None } => DeviceResult::Synced { at },
        other => other,
    }
}

struct DeviceCycle<'a> {
    session: &'a Session,
    clipboard_dir: &'a Path,
    events: &'a EventSink,
    stop: &'a watch::Receiver<bool>,
    device_applied: &'a Arc<Mutex<EchoSet>>,
    host_sent: &'a Arc<Mutex<EchoSet>>,
    cancel: &'a Arc<CancelToken>,
}

impl DeviceCycle<'_> {
    fn emit_progress(&self, phase: &'static str, done: u64, total: u64) {
        let pct = if total > 0 {
            progress_pct(done, total)
        } else if phase == "done" {
            100
        } else {
            0
        };
        self.events.send(ClipboardEvent::Progress {
            direction: "device_to_host",
            phase,
            stage: "data",
            done,
            total,
            pct,
        });
    }

    fn emit_notice(&self, kind: &'static str, message: String) {
        self.events.send(ClipboardEvent::Notice { kind, message });
    }

    fn fail(&self, done: u64, total: u64, kind: &'static str, message: String) -> DeviceResult {
        self.emit_progress("error", done, total);
        tracing::debug!("clipboard device transfer failed: {kind}: {message}");
        DeviceResult::Notice { kind, message }
    }

    fn is_cancelled(&self, snap: u64) -> bool {
        self.cancel.cancelled(snap) || *self.stop.borrow()
    }
}

async fn open_pasteboard_stream(session: &Session) -> Result<Box<dyn ReadWrite>, PasteError> {
    let port = session
        .service_port(PASTEBOARD_SERVICE)
        .ok_or(PasteError::Disconnected)?;
    let mut adapter = session.adapter.clone();
    let stream = adapter.connect(port).await.map_err(|e| match e.kind() {
        // The adapter task has exited: no later connect can succeed on this
        // session, so the engine has to rebuild the tunnel.
        std::io::ErrorKind::NetworkUnreachable | std::io::ErrorKind::BrokenPipe => {
            PasteError::Disconnected
        }
        // Channel timeouts and SYN timeouts happen while a large upload keeps
        // the userspace TCP stack busy; they are transient, not a dead tunnel.
        _ => PasteError::TimedOut,
    })?;
    Ok(Box::new(stream))
}

async fn pull_policy(session: &Session, policy: PullPolicy) -> Result<Snapshot, PasteError> {
    let mut stream = open_pasteboard_stream(session).await?;
    pull(&mut stream, policy).await
}

/// Pull bounded by the policy timeout and the stop signal. A stop is reported
/// as `Cancelled` so the caller closes its progress card and exits.
async fn pull_or_stop(
    cycle: &DeviceCycle<'_>,
    policy: PullPolicy,
) -> Result<Snapshot, PasteError> {
    tokio::select! {
        _ = wait_stop(cycle.stop) => Err(PasteError::Cancelled),
        result = pull_policy(cycle.session, policy) => result,
    }
}

/// Change ID from the bounded description pull. `None` when the pasteboard
/// went remote in the meantime.
async fn describe_change(cycle: &DeviceCycle<'_>) -> Result<Option<PasteboardChange>, PasteError> {
    let snapshot = pull_or_stop(cycle, PullPolicy::Threshold(DESCRIPTION_BYTES)).await?;
    if snapshot.remote {
        return Ok(None);
    }
    Ok(snapshot.change)
}

/// Current change ID: the listed one when present, otherwise a bounded
/// description pull (some phones only report it there).
async fn read_current_change(
    cycle: &DeviceCycle<'_>,
    listed: Option<PasteboardChange>,
) -> Result<Option<PasteboardChange>, PasteError> {
    match listed {
        Some(change) => Ok(Some(change)),
        None => describe_change(cycle).await,
    }
}

/// Re-reads the current change ID with no progress state; `None` means the
/// check itself failed, `Some(None)` means the pasteboard is remote.
async fn current_change_or_unknown(
    cycle: &DeviceCycle<'_>,
) -> Option<Option<PasteboardChange>> {
    let listed = match pull_or_stop(cycle, PullPolicy::AllPromised).await {
        Ok(snapshot) if snapshot.remote => return Some(None),
        Ok(snapshot) => snapshot.change,
        Err(_) => return None,
    };
    read_current_change(cycle, listed).await.ok()
}

fn transfer_timeout(expected: Option<u64>) -> Duration {
    let size = expected.unwrap_or(files::MAX_FILE_SIZE);
    Duration::from_secs(60)
        .saturating_add(Duration::from_secs(size.div_ceil(1024 * 1024)))
}

struct Incoming {
    dir: PathBuf,
    keep: bool,
}

impl Incoming {
    fn create(clipboard_dir: &Path) -> Result<Self, String> {
        let dir = clipboard_dir.join(format!("{INCOMING_PREFIX}{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).map_err(|e| format!("folder staging clipboard: {e}"))?;
        Ok(Self { dir, keep: false })
    }

    /// Hands the staging folder over to the Windows clipboard, which keeps
    /// pointing at it until the next copy.
    fn keep(&mut self) {
        self.keep = true;
    }
}

impl Drop for Incoming {
    fn drop(&mut self) {
        // Also runs when the clipboard task is aborted mid-transfer (shutdown,
        // stop timeout), where no explicit cleanup branch gets to execute.
        if !self.keep {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

fn cleanup_old_incoming(clipboard_dir: &Path, keep: &str) {
    // The Windows clipboard now points into the kept folder, so older received
    // folders are no longer referenced and can be removed.
    if let Ok(entries) = fs::read_dir(clipboard_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.starts_with(INCOMING_PREFIX) && name != keep {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }
}

fn publish_incoming(
    cycle: &DeviceCycle<'_>,
    mut incoming: Incoming,
    path: &Path,
    bytes: u64,
    digest: [u8; 32],
) -> DeviceResult {
    let files = [path.to_path_buf()];
    if !win::clipboard_write_files(&files) {
        let _ = fs::remove_dir_all(&incoming.dir);
        return cycle.fail(0, bytes, "host_write_failed", NOTICE_HOST_WRITE_FAILED.into());
    }
    incoming.keep();
    echo_record(cycle.device_applied, files_fingerprint(&files));
    if let Some(keep) = incoming.dir.file_name().and_then(OsStr::to_str) {
        cleanup_old_incoming(cycle.clipboard_dir, keep);
    }
    let name = path.file_name().and_then(OsStr::to_str).unwrap_or("file");
    cycle.emit_progress("done", bytes, bytes);
    cycle.events.send(ClipboardEvent::Synced {
        direction: "device_to_host",
        kind: "file",
        bytes,
    });
    tracing::info!(
        "clipboard file <- device: {name} ({bytes} B, sha256 {})",
        hex_encode(&digest)
    );
    DeviceResult::Synced { at: None }
}

async fn store_inline(cycle: &DeviceCycle<'_>, name: &str, data: &[u8]) -> DeviceResult {
    let bytes = data.len() as u64;
    if bytes > files::MAX_FILE_SIZE {
        return cycle.fail(0, bytes, "device_files_too_large", NOTICE_DEVICE_FILES_TOO_LARGE.into());
    }
    cycle.emit_progress("start", 0, bytes);
    let incoming = match Incoming::create(cycle.clipboard_dir) {
        Ok(incoming) => incoming,
        Err(detail) => {
            return cycle.fail(0, bytes, "device_file_error", format!("{NOTICE_DEVICE_FILE_ERROR} {detail}"));
        }
    };
    let path = incoming.dir.join(name);
    let file = match fs::File::create(&path) {
        Ok(file) => file,
        Err(error) => {
            let _ = fs::remove_dir_all(&incoming.dir);
            return cycle.fail(0, bytes, "device_file_error", format!("{NOTICE_DEVICE_FILE_ERROR} {error}"));
        }
    };
    let mut sink = FileSink::new(file);
    if let Err(error) = sink.write_all(data).await {
        drop(sink);
        let _ = fs::remove_dir_all(&incoming.dir);
        return cycle.fail(0, bytes, "device_file_error", format!("{NOTICE_DEVICE_FILE_ERROR} {error}"));
    }
    let digest = sink.digest();
    if let Err(error) = sink.sync_all() {
        let _ = fs::remove_dir_all(&incoming.dir);
        return cycle.fail(0, bytes, "device_file_error", format!("{NOTICE_DEVICE_FILE_ERROR} {error}"));
    }
    cycle.emit_progress("progress", bytes, bytes);
    publish_incoming(cycle, incoming, &path, bytes, digest)
}

enum FileFetch {
    Ok { bytes: u64, digest: [u8; 32] },
    Cancelled { done: u64, total: u64 },
    Expired,
    Gone,
    TooLarge,
    Unsupported,
    Failed(String),
    Transient(PasteError),
}

async fn fetch_file_stream(
    cycle: &DeviceCycle<'_>,
    offer: &FileOffer,
    path: &Path,
) -> FileFetch {
    let mut stream = match open_pasteboard_stream(cycle.session).await {
        Ok(stream) => stream,
        Err(error) => return FileFetch::Transient(error),
    };
    let file = match fs::File::create(path) {
        Ok(file) => file,
        Err(error) => return FileFetch::Failed(format!("{error}")),
    };
    let mut sink = FileSink::new(file);
    let expected = (offer.size > 0).then_some(offer.size);
    let cancel_snap = cycle.cancel.snapshot();
    let mut last_emit: Option<Instant> = None;
    let mut seen_done = 0u64;
    let mut seen_total = offer.size;
    let mut progress = |done: u64, total: u64| {
        seen_done = done;
        seen_total = total;
        if last_emit.is_none_or(|at| at.elapsed() >= Duration::from_millis(200)) {
            last_emit = Some(Instant::now());
            cycle.emit_progress("progress", done, total);
        }
    };
    let mut is_cancelled = || cycle.is_cancelled(cancel_snap);
    let result = tokio::time::timeout(
        transfer_timeout(expected),
        fetch_file(
            &mut stream,
            &offer.uti,
            expected,
            offer.change.as_ref(),
            &mut sink,
            &mut progress,
            &mut is_cancelled,
        ),
    )
    .await;
    match result {
        Ok(Ok(bytes)) => {
            let digest = sink.digest();
            match sink.sync_all() {
                Ok(()) => FileFetch::Ok { bytes, digest },
                Err(error) => FileFetch::Failed(format!("sync staging file: {error}")),
            }
        }
        Ok(Err(PasteError::Cancelled)) => FileFetch::Cancelled {
            done: seen_done,
            total: seen_total.max(offer.size),
        },
        Ok(Err(PasteError::OfferExpired)) => FileFetch::Expired,
        Ok(Err(PasteError::DataUnavailable | PasteError::SizeMismatch)) => FileFetch::Gone,
        Ok(Err(PasteError::TooLarge)) => FileFetch::TooLarge,
        Ok(Err(PasteError::UnsupportedPayload)) => FileFetch::Unsupported,
        Ok(Err(error)) if error.is_transient() => FileFetch::Transient(error),
        Ok(Err(error)) => FileFetch::Failed(error.to_string()),
        Err(_) if cycle.is_cancelled(cancel_snap) => FileFetch::Cancelled {
            done: seen_done,
            total: seen_total.max(offer.size),
        },
        Err(_) => FileFetch::Transient(PasteError::TimedOut),
    }
}

async fn handle_file_offer(
    cycle: &DeviceCycle<'_>,
    listing: &Snapshot,
    uti: &str,
) -> DeviceResult {
    if file_offer_count(listing) > 1 {
        return DeviceResult::Notice {
            kind: "device_file_multiple",
            message: NOTICE_DEVICE_FILE_MULTIPLE.into(),
        };
    }
    // thresholdData(256 KiB) returns the payload inline for small files and
    // only the size for large ones.
    let described = match pull_or_stop(cycle, PullPolicy::Threshold(DESCRIPTION_BYTES)).await {
        Ok(snapshot) => snapshot,
        Err(PasteError::Cancelled) => return DeviceResult::Retry,
        Err(error) if error.is_transient() => {
            tracing::debug!("clipboard file description retry: {error}");
            return DeviceResult::Retry;
        }
        Err(PasteError::TooLarge) => {
            return cycle.fail(0, 0, "device_files_too_large", NOTICE_DEVICE_FILES_TOO_LARGE.into());
        }
        Err(error) => {
            return cycle.fail(0, 0, "device_file_error", format!("{NOTICE_DEVICE_FILE_ERROR} {error}"));
        }
    };
    if described.remote {
        return DeviceResult::Remote;
    }
    if listing.has_different_change(&described) {
        return DeviceResult::Skip;
    }
    tracing::debug!("clipboard file description: {}", described.describe_listing());
    let described_key = resolved_key(&described);
    let offer = describe_file(described, uti.to_owned(), listing.change.clone());
    tracing::debug!(
        "clipboard file offer: name={} uti={} size={} inline={}",
        offer.name,
        offer.uti,
        offer.size,
        offer.data.as_ref().map_or(0, Vec::len)
    );
    if offer.size > files::MAX_FILE_SIZE {
        return cycle.fail(0, 0, "device_files_too_large", NOTICE_DEVICE_FILES_TOO_LARGE.into());
    }
    if let Some(data) = &offer.data {
        let result = store_inline(cycle, &offer.name, data).await;
        return with_at(result, described_key);
    }

    // Re-list before opening the payload stream: a newer copy replaces the
    // offered file, and a remote pasteboard cannot be read.
    let current = match pull_or_stop(cycle, PullPolicy::AllPromised).await {
        Ok(snapshot) => snapshot,
        Err(PasteError::Cancelled) => return DeviceResult::Retry,
        Err(error) if error.is_transient() => return DeviceResult::Retry,
        Err(error) => {
            return cycle.fail(0, 0, "device_file_error", format!("{NOTICE_DEVICE_FILE_ERROR} {error}"));
        }
    };
    if current.remote {
        return DeviceResult::Skip;
    }
    if let Some(expected) = &offer.change {
        let listed = current.change;
        let current_change = match read_current_change(cycle, listed).await {
            Ok(change) => change,
            Err(PasteError::Cancelled) => return DeviceResult::Retry,
            Err(error) if error.is_transient() => return DeviceResult::Retry,
            Err(error) => {
                return cycle.fail(0, 0, "device_file_error", format!("{NOTICE_DEVICE_FILE_ERROR} {error}"));
            }
        };
        if current_change.as_ref() != Some(expected) {
            return DeviceResult::Skip;
        }
    }

    let incoming = match Incoming::create(cycle.clipboard_dir) {
        Ok(incoming) => incoming,
        Err(detail) => {
            return cycle.fail(0, offer.size, "device_file_error", format!("{NOTICE_DEVICE_FILE_ERROR} {detail}"));
        }
    };
    let path = incoming.dir.join(&offer.name);
    cycle.emit_progress("start", 0, offer.size);
    let outcome = fetch_file_stream(cycle, &offer, &path).await;
    match outcome {
        FileFetch::Ok { bytes, digest } => {
            if let Some(expected) = &offer.change {
                let current = match pull_or_stop(cycle, PullPolicy::AllPromised).await {
                    Ok(snapshot) => snapshot,
                    Err(error) => {
                        let _ = fs::remove_dir_all(&incoming.dir);
                        cycle.emit_progress("error", 0, bytes);
                        if error.is_transient() || matches!(error, PasteError::Cancelled) {
                            return DeviceResult::Retry;
                        }
                        return cycle.fail(0, bytes, "device_file_error", format!("{NOTICE_DEVICE_FILE_ERROR} {error}"));
                    }
                };
                let verified = if current.remote {
                    Ok(None)
                } else {
                    read_current_change(cycle, current.change).await
                };
                let verified = match verified {
                    Ok(change) => change,
                    Err(error) if error.is_transient() || matches!(error, PasteError::Cancelled) => {
                        let _ = fs::remove_dir_all(&incoming.dir);
                        cycle.emit_progress("error", 0, bytes);
                        tracing::debug!("clipboard file recheck retry: {error}");
                        return DeviceResult::Retry;
                    }
                    Err(error) => {
                        let _ = fs::remove_dir_all(&incoming.dir);
                        return cycle.fail(0, bytes, "device_file_error", format!("{NOTICE_DEVICE_FILE_ERROR} {error}"));
                    }
                };
                if verified.as_ref() != Some(expected) {
                    // A newer copy replaced the promise while it was streamed.
                    let _ = fs::remove_dir_all(&incoming.dir);
                    cycle.emit_progress("error", 0, bytes);
                    return DeviceResult::Synced { at: None };
                }
            }
            publish_incoming(cycle, incoming, &path, bytes, digest)
        }
        FileFetch::Cancelled { done, total } => {
            let _ = fs::remove_dir_all(&incoming.dir);
            emit_cancelled(cycle.events, "device_to_host", done, total);
            DeviceResult::Synced { at: None }
        }
        FileFetch::Expired => {
            let _ = fs::remove_dir_all(&incoming.dir);
            cycle.emit_progress("error", 0, offer.size);
            DeviceResult::Synced { at: None }
        }
        FileFetch::Gone => {
            let _ = fs::remove_dir_all(&incoming.dir);
            cycle.fail(0, offer.size, "device_missing_data", NOTICE_DEVICE_FILE_MISSING.into())
        }
        FileFetch::TooLarge => {
            let _ = fs::remove_dir_all(&incoming.dir);
            cycle.fail(0, offer.size, "device_files_too_large", NOTICE_DEVICE_FILES_TOO_LARGE.into())
        }
        FileFetch::Unsupported => {
            let _ = fs::remove_dir_all(&incoming.dir);
            cycle.fail(0, offer.size, "device_file_unavailable", NOTICE_DEVICE_FILE_UNSUPPORTED.into())
        }
        FileFetch::Failed(detail) => {
            let _ = fs::remove_dir_all(&incoming.dir);
            cycle.fail(0, offer.size, "device_file_error", format!("{NOTICE_DEVICE_FILE_ERROR} {detail}"))
        }
        FileFetch::Transient(error) => {
            let _ = fs::remove_dir_all(&incoming.dir);
            // Truncation or a broken request may mean the promise was replaced
            // while the phone was writing it; only report a failure if that is
            // proven, otherwise retry from a fresh listing.
            let mut replaced = false;
            if matches!(error, PasteError::Truncated | PasteError::Request) {
                if let Some(expected) = &offer.change {
                    if let Some(current) = current_change_or_unknown(cycle).await {
                        replaced = current.as_ref() != Some(expected);
                    }
                }
            }
            cycle.emit_progress("error", 0, offer.size);
            if replaced {
                return DeviceResult::Synced { at: None };
            }
            tracing::debug!("clipboard file fetch retry: {error}");
            DeviceResult::Retry
        }
    }
}

fn local_name_collides(name: &str, used: &[String]) -> bool {
    // Windows directories are case-insensitive (A.txt and a.txt are one file),
    // so collision checks must fold case the same way.
    let folded = name.to_lowercase();
    used.iter().any(|existing| existing.to_lowercase() == folded)
}

fn unique_local_name(base: &str, index: usize, used: &[String]) -> String {
    let mut name = safe_name(base, "bin").unwrap_or_else(|| fallback_name("bin"));
    let mut n = index + 1;
    while local_name_collides(&name, used) {
        let candidate_base = format!("{n}-{base}");
        name = safe_name(&candidate_base, "bin").unwrap_or_else(|| {
            let fallback = fallback_name("bin");
            match fallback.rsplit_once('.') {
                Some((stem, ext)) => format!("{stem}-{n}.{ext}"),
                None => format!("{fallback}-{n}"),
            }
        });
        n = n.saturating_add(1);
    }
    name
}

/// Fallback for pasteboard items that carry an inline or promised
/// `public.file-url` without a file descriptor. CoreDevice only exposes the
/// `Temporary` domain, so files elsewhere are refused with a notice.
async fn receive_file_urls(cycle: &DeviceCycle<'_>, listing: Snapshot) -> DeviceResult {
    let pull_inline = async |policy: PullPolicy| -> Result<Snapshot, PasteError> {
        pull_or_stop(cycle, policy).await
    };
    let current = match pull_inline(PullPolicy::PromiseSecondary).await {
        Ok(snapshot) => snapshot,
        Err(PasteError::Cancelled) => return DeviceResult::Retry,
        Err(error) if error.is_transient() => return DeviceResult::Retry,
        Err(PasteError::TooLarge) => {
            return cycle.fail(0, 0, "device_files_too_large", NOTICE_DEVICE_FILES_TOO_LARGE.into());
        }
        Err(error) => {
            return cycle.fail(0, 0, "device_file_error", format!("{NOTICE_DEVICE_FILE_ERROR} {error}"));
        }
    };
    if current.remote {
        return DeviceResult::Remote;
    }
    if !current.matches_listing(&listing) {
        return DeviceResult::Skip;
    }
    let mut urls = current.inline_file_urls();
    if urls.is_empty() {
        let resolved = match pull_inline(PullPolicy::AllResolved).await {
            Ok(snapshot) => snapshot,
            Err(PasteError::Cancelled) => return DeviceResult::Retry,
            Err(error) if error.is_transient() => return DeviceResult::Retry,
            Err(PasteError::TooLarge) => {
                return cycle.fail(0, 0, "device_files_too_large", NOTICE_DEVICE_FILES_TOO_LARGE.into());
            }
            Err(error) => {
                return cycle.fail(0, 0, "device_file_error", format!("{NOTICE_DEVICE_FILE_ERROR} {error}"));
            }
        };
        if resolved.remote {
            return DeviceResult::Remote;
        }
        if !resolved.matches_listing(&listing) {
            return DeviceResult::Skip;
        }
        urls = resolved.inline_file_urls();
    }
    let fresh: Vec<String> = urls
        .into_iter()
        .filter(|url| {
            parse_file_url(url.as_bytes()).is_none_or(|path| {
                !echo_contains(cycle.host_sent, &fingerprint(device_path_key(&path)))
            })
        })
        .collect();
    if fresh.is_empty() {
        return DeviceResult::Skip;
    }

    let domain = Domain::temporary();
    let mut service = match FileService::connect(cycle.session, &domain).await {
        Ok(service) => service,
        Err(error) => {
            return cycle.fail(0, 0, "device_file_error", format!("{NOTICE_DEVICE_FILE_ERROR} file service: {error}"));
        }
    };
    let root = match service.real_path(".").await {
        Ok(root) => root,
        Err(error) => {
            return cycle.fail(0, 0, "device_file_error", format!("{NOTICE_DEVICE_FILE_ERROR} {error}"));
        }
    };

    let mut incoming = match Incoming::create(cycle.clipboard_dir) {
        Ok(incoming) => incoming,
        Err(detail) => {
            return cycle.fail(0, 0, "device_file_error", format!("{NOTICE_DEVICE_FILE_ERROR} {detail}"));
        }
    };
    let mut planned: Vec<(String, PathBuf)> = Vec::with_capacity(fresh.len());
    let mut used_names: Vec<String> = Vec::with_capacity(fresh.len());
    let mut total_known = true;
    let mut total: u64 = 0;
    for (index, url) in fresh.iter().enumerate() {
        let Some(path) = parse_file_url(url.as_bytes()) else {
            let _ = fs::remove_dir_all(&incoming.dir);
            tracing::debug!("clipboard file-url unparsable: {url}");
            return cycle.fail(0, 0, "device_file_unavailable", NOTICE_DEVICE_FILE_OUTSIDE.into());
        };
        let Some(relative) = relative_to_temp_root(&path, &root) else {
            let _ = fs::remove_dir_all(&incoming.dir);
            tracing::debug!("clipboard file-url outside temporary root: url={url} path={path} root={root}");
            return cycle.fail(0, 0, "device_file_unavailable", NOTICE_DEVICE_FILE_OUTSIDE.into());
        };
        match service.file_size(&relative).await {
            Some(size) if size > files::MAX_FILE_SIZE => {
                let _ = fs::remove_dir_all(&incoming.dir);
                return cycle.fail(0, 0, "device_files_too_large", NOTICE_DEVICE_FILES_TOO_LARGE.into());
            }
            Some(size) => match total.checked_add(size) {
                Some(sum) if sum <= files::MAX_FILE_SIZE => total = sum,
                _ => {
                    let _ = fs::remove_dir_all(&incoming.dir);
                    return cycle.fail(0, 0, "device_files_too_large", NOTICE_DEVICE_FILES_TOO_LARGE.into());
                }
            },
            None => total_known = false,
        }
        let base = path.rsplit('/').next().unwrap_or_default();
        let name = unique_local_name(base, index, &used_names);
        used_names.push(name.clone());
        planned.push((relative, incoming.dir.join(name)));
    }

    let shown_total = if total_known { total } else { 0 };
    cycle.emit_progress("start", 0, shown_total);
    let snap = cycle.cancel.snapshot();
    let mut done_base: u64 = 0;
    let mut local_paths: Vec<PathBuf> = Vec::with_capacity(planned.len());
    for (remote_relative, local) in &planned {
        if cycle.is_cancelled(snap) {
            let _ = fs::remove_dir_all(&incoming.dir);
            emit_cancelled(cycle.events, "device_to_host", done_base, shown_total);
            return DeviceResult::Synced { at: None };
        }
        let mut on_progress = |file_done: u64, file_total: u64| {
            let total = if total_known { total } else { done_base + file_total };
            cycle.emit_progress("progress", done_base + file_done, total);
        };
        let is_cancelled = || cycle.is_cancelled(snap);
        let mut transfer = Transfer {
            is_cancelled: &is_cancelled,
            on_progress: &mut on_progress,
        };
        match files::download_file(cycle.session, &domain, remote_relative, local, &mut transfer).await {
            Ok(written) => {
                done_base += written;
                local_paths.push(local.clone());
            }
            Err(error) => {
                let _ = fs::remove_dir_all(&incoming.dir);
                if cycle.is_cancelled(snap) {
                    emit_cancelled(cycle.events, "device_to_host", done_base, shown_total);
                    return DeviceResult::Synced { at: None };
                }
                return cycle.fail(
                    done_base,
                    if total_known { total } else { 0 },
                    "device_file_error",
                    format!("{NOTICE_DEVICE_FILE_ERROR} {error}"),
                );
            }
        }
    }

    if !win::clipboard_write_files(&local_paths) {
        let _ = fs::remove_dir_all(&incoming.dir);
        return cycle.fail(0, shown_total, "host_write_failed", NOTICE_HOST_WRITE_FAILED.into());
    }
    incoming.keep();
    echo_record(cycle.device_applied, files_fingerprint(&local_paths));
    if let Some(keep) = incoming.dir.file_name().and_then(OsStr::to_str) {
        cleanup_old_incoming(cycle.clipboard_dir, keep);
    }
    let final_total = if total_known { total } else { done_base };
    cycle.emit_progress("done", final_total, final_total);
    cycle.events.send(ClipboardEvent::Synced {
        direction: "device_to_host",
        kind: "file",
        bytes: final_total,
    });
    tracing::debug!(
        "clipboard file <- device ({} file, {final_total} B)",
        local_paths.len()
    );
    DeviceResult::Synced { at: None }
}

async fn accept_text(cycle: &DeviceCycle<'_>, text: String) -> DeviceResult {
    let fp = fingerprint(&text);
    if echo_contains(cycle.host_sent, &fp) {
        return DeviceResult::Skip;
    }
    let bytes = text.len() as u64;
    cycle.emit_progress("start", 0, bytes);
    if !win::clipboard_write_text(&text) {
        return cycle.fail(0, bytes, "host_write_failed", NOTICE_HOST_WRITE_FAILED.into());
    }
    echo_record(cycle.device_applied, fp);
    cycle.emit_progress("done", bytes, bytes);
    cycle.events.send(ClipboardEvent::Synced {
        direction: "device_to_host",
        kind: "text",
        bytes,
    });
    tracing::debug!("clipboard text <- device ({bytes} B)");
    DeviceResult::Synced { at: None }
}

async fn read_text_target(
    cycle: &DeviceCycle<'_>,
    listing: Snapshot,
    target: TextTarget,
) -> DeviceResult {
    let deadline = tokio::time::Instant::now() + TEXT_DEADLINE;
    // A primary web archive may be the only representation of an image, so
    // probe it first; otherwise ask only for the text representation.
    let mut policy = if primary_is_webarchive(&listing) {
        PullPolicy::PromiseSecondary
    } else {
        PullPolicy::Threshold(DESCRIPTION_BYTES)
    };
    let mut expected: Option<u64> = None;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            tracing::debug!("clipboard text read timed out");
            return DeviceResult::Retry;
        }
        let pulled = tokio::select! {
            _ = wait_stop(cycle.stop) => return DeviceResult::Retry,
            result = tokio::time::timeout(remaining, pull_policy(cycle.session, policy)) => result,
        };
        let mut current = match pulled {
            Ok(Ok(snapshot)) => snapshot,
            Ok(Err(PasteError::Cancelled)) | Ok(Err(PasteError::TimedOut)) | Err(_) => {
                tracing::debug!("clipboard text pull timed out");
                return DeviceResult::Retry;
            }
            Ok(Err(error)) if error.is_transient() => {
                tracing::debug!("clipboard text pull retry: {error}");
                return DeviceResult::Retry;
            }
            Ok(Err(PasteError::TooLarge)) => {
                return cycle.fail(0, 0, "device_files_too_large", NOTICE_DEVICE_TEXT_TOO_LARGE.into());
            }
            Ok(Err(error)) => {
                return cycle.fail(0, 0, "device_missing_data", format!("{NOTICE_DEVICE_TEXT_MISSING} {error}"));
            }
        };
        if current.remote {
            return DeviceResult::Remote;
        }
        // Do not consume an intervening copy; the next poll dispatches it from
        // its own listing (for example when the user switched to Files).
        if !current.matches_listing(&listing) {
            return DeviceResult::Skip;
        }
        if policy == PullPolicy::PromiseSecondary {
            if let Some(text) = current.take_text() {
                let key = resolved_key(&current);
                return with_at(accept_text(cycle, text).await, key);
            }
            policy = PullPolicy::Threshold(DESCRIPTION_BYTES);
            continue;
        }
        let Some(mut entry) = current
            .item_mut(target.index)
            .and_then(|item| item.take_entry(target.uti))
        else {
            return cycle.fail(0, 0, "device_missing_data", NOTICE_DEVICE_TEXT_MISSING.into());
        };
        if let Some(data) = entry.remove("data") {
            let Some(text) = decode_text(&data) else {
                return cycle.fail(0, 0, "device_missing_data", NOTICE_DEVICE_TEXT_INVALID.into());
            };
            if expected.is_some_and(|size| text.len() as u64 != size) {
                return cycle.fail(0, 0, "device_missing_data", NOTICE_DEVICE_TEXT_MISSING.into());
            }
            let key = resolved_key(&current);
            return with_at(accept_text(cycle, text).await, key);
        }
        // thresholdData excludes an exact match. Retry once using the size of
        // this same representation, never an adjacent URL or metadata.
        let size = entry
            .get("size")
            .and_then(|value| value.as_unsigned_integer());
        let Some(size) = size.filter(|&n| {
            expected.is_none() && (DESCRIPTION_BYTES as u64..=MAX_TEXT_BYTES).contains(&n)
        }) else {
            return cycle.fail(0, 0, "device_missing_data", NOTICE_DEVICE_TEXT_MISSING.into());
        };
        expected = Some(size);
        policy = if size <= MAX_RETRY_BYTES {
            PullPolicy::Threshold(size as i64 + 1)
        } else {
            PullPolicy::AllResolved
        };
    }
}

async fn handle_text_listing(cycle: &DeviceCycle<'_>, listing: Snapshot) -> DeviceResult {
    if let Some(target) = secondary_text_target(&listing) {
        return read_text_target(cycle, listing, target).await;
    }
    let mut secondary = match pull_or_stop(cycle, PullPolicy::PromiseSecondary).await {
        Ok(snapshot) => snapshot,
        Err(PasteError::Cancelled) | Err(PasteError::TimedOut) => return DeviceResult::Retry,
        Err(error) if error.is_transient() => {
            tracing::debug!("clipboard text secondary pull retry: {error}");
            return DeviceResult::Retry;
        }
        Err(PasteError::TooLarge) => {
            return cycle.fail(0, 0, "device_files_too_large", NOTICE_DEVICE_TEXT_TOO_LARGE.into());
        }
        Err(error) => {
            return cycle.fail(0, 0, "device_missing_data", format!("{NOTICE_DEVICE_TEXT_MISSING} {error}"));
        }
    };
    if secondary.remote {
        return DeviceResult::Remote;
    }
    if file_content_type(&secondary).is_some() {
        // The phone switched to a Files copy between the listing and content pull.
        return DeviceResult::Skip;
    }
    // Photos copies carry raster UTIs without a file descriptor. Prefer the
    // image over any accompanying caption text (CopiaGo `read_content`).
    if let Some((index, uti, bytes)) = secondary.take_image() {
        let alternate = if uti == HEIC_UTI {
            match secondary.change.clone() {
                Some(change) => heic_alternate(cycle, index, &change).await,
                None => None,
            }
        } else {
            None
        };
        let (uti, bytes) = alternate.unwrap_or((uti, bytes));
        let name = fallback_name(extension_for(&uti).unwrap_or("bin"));
        return with_at(store_inline(cycle, &name, &bytes).await, resolved_key(&secondary));
    }
    // Some apps advertise raster bytes as a secondary type; resolve them.
    if secondary.declares_image() {
        let mut resolved = match pull_or_stop(cycle, PullPolicy::AllResolved).await {
            Ok(snapshot) => snapshot,
            Err(PasteError::Cancelled) => return DeviceResult::Retry,
            Err(error) if error.is_transient() => {
                tracing::debug!("clipboard image resolved pull retry: {error}");
                return DeviceResult::Retry;
            }
            Err(PasteError::TooLarge) => {
                return cycle.fail(0, 0, "device_files_too_large", NOTICE_DEVICE_FILES_TOO_LARGE.into());
            }
            Err(error) => {
                return cycle.fail(0, 0, "device_missing_data", format!("{NOTICE_DEVICE_IMAGE_MISSING} {error}"));
            }
        };
        if resolved.remote {
            return DeviceResult::Remote;
        }
        if secondary.has_different_change(&resolved) || file_content_type(&resolved).is_some() {
            return DeviceResult::Skip;
        }
        let Some((_, uti, bytes)) = resolved.take_image() else {
            return cycle.fail(0, 0, "device_missing_data", NOTICE_DEVICE_IMAGE_MISSING.into());
        };
        let name = fallback_name(extension_for(&uti).unwrap_or("bin"));
        return with_at(store_inline(cycle, &name, &bytes).await, resolved_key(&resolved));
    }
    if let Some(text) = secondary.take_text() {
        let key = resolved_key(&secondary);
        return with_at(accept_text(cycle, text).await, key);
    }
    if secondary.types().next().is_none() {
        return DeviceResult::Skip;
    }
    DeviceResult::Notice {
        kind: "device_non_text",
        message: NOTICE_DEVICE_OTHER.into(),
    }
}

/// Photos video copies arrive as a promised movie representation with no file
/// descriptor (live: `public.mpeg-4` + `com.apple.mobileslideshow.asset.localidentifier`).
/// `allResolved` is asked to inline it; the result is bounded by `MAX_CONTENT_BODY`.
async fn handle_video_listing(cycle: &DeviceCycle<'_>, listing: Snapshot) -> DeviceResult {
    let mut resolved = match pull_or_stop(cycle, PullPolicy::AllResolved).await {
        Ok(snapshot) => snapshot,
        Err(PasteError::Cancelled) => return DeviceResult::Retry,
        Err(error) if error.is_transient() => {
            tracing::debug!("clipboard video resolved pull retry: {error}");
            return DeviceResult::Retry;
        }
        Err(PasteError::TooLarge) => {
            return cycle.fail(0, 0, "device_files_too_large", NOTICE_DEVICE_FILES_TOO_LARGE.into());
        }
        Err(error) => {
            return cycle.fail(0, 0, "device_missing_data", format!("{NOTICE_DEVICE_VIDEO_MISSING} {error}"));
        }
    };
    if resolved.remote {
        return DeviceResult::Remote;
    }
    if listing.has_different_change(&resolved) || file_content_type(&resolved).is_some() {
        return DeviceResult::Skip;
    }
    let Some((_, uti, bytes)) = resolved.take_video() else {
        tracing::debug!(
            "clipboard video allResolved returned no inline payload: {}",
            resolved.describe_listing()
        );
        return cycle.fail(0, 0, "device_missing_data", NOTICE_DEVICE_VIDEO_MISSING.into());
    };
    tracing::debug!(
        "clipboard video resolved: uti={uti} bytes={} | {}",
        bytes.len(),
        resolved.describe_listing()
    );
    let name = fallback_name(video_extension(&uti));
    with_at(store_inline(cycle, &name, &bytes).await, resolved_key(&resolved))
}

/// Asks the phone to transcode a HEIC photo to JPEG, then PNG. A RESOLVE reply
/// has no change ID, so the listing is re-read before accepting bytes; any
/// failure keeps the original HEIC payload.
async fn heic_alternate(
    cycle: &DeviceCycle<'_>,
    item_index: usize,
    change: &PasteboardChange,
) -> Option<(String, Vec<u8>)> {
    tokio::time::timeout(ALTERNATE_TIMEOUT, async {
        let mut current = pull_or_stop(cycle, PullPolicy::AllPromised).await.ok()?;
        if current.remote || current.change.as_ref() != Some(change) {
            return None;
        }
        for (position, uti) in HEIC_ALTERNATIVES.into_iter().enumerate() {
            let last = position + 1 == HEIC_ALTERNATIVES.len();
            if !current
                .item(item_index)
                .is_some_and(|item| item.permits_alternate(uti))
            {
                continue;
            }
            let resolved = match open_pasteboard_stream(cycle.session).await {
                Ok(mut stream) => {
                    match tokio::time::timeout(
                        RESOLVE_TIMEOUT,
                        resolve_image(&mut stream, item_index, uti),
                    )
                    .await
                    {
                        Ok(result) => result,
                        Err(_) => Err(PasteError::TimedOut),
                    }
                }
                Err(error) => Err(error),
            };
            let bytes = match resolved {
                Ok(bytes) if looks_like_alternate(uti, &bytes) => Some(bytes),
                _ => None,
            };
            if bytes.is_none() && last {
                return None;
            }
            current = pull_or_stop(cycle, PullPolicy::AllPromised).await.ok()?;
            if current.remote || current.change.as_ref() != Some(change) {
                return None;
            }
            if let Some(bytes) = bytes {
                if current.item(item_index).is_some_and(|item| item.declares(uti)) {
                    tracing::debug!("clipboard HEIC resolved as {uti}");
                    return Some((uti.to_owned(), bytes));
                }
            }
        }
        None
    })
    .await
    .ok()
    .flatten()
}

async fn process_listing(cycle: &DeviceCycle<'_>, snapshot: Snapshot) -> DeviceResult {
    if let Some(uti) = file_content_type(&snapshot) {
        return handle_file_offer(cycle, &snapshot, uti).await;
    }
    if snapshot.declares_file_url() {
        return receive_file_urls(cycle, snapshot).await;
    }
    if snapshot.declares_text() || snapshot.declares_image() {
        return handle_text_listing(cycle, snapshot).await;
    }
    if snapshot.declares_video() {
        return handle_video_listing(cycle, snapshot).await;
    }
    if snapshot.types().next().is_none() {
        return DeviceResult::Skip;
    }
    DeviceResult::Notice {
        kind: "device_non_text",
        message: NOTICE_DEVICE_OTHER.into(),
    }
}

#[allow(clippy::too_many_arguments)]
async fn device_loop(
    session: Session,
    clipboard_dir: PathBuf,
    events: EventSink,
    mut stop: watch::Receiver<bool>,
    device_applied: Arc<Mutex<EchoSet>>,
    host_sent: Arc<Mutex<EchoSet>>,
    cancel: Arc<CancelToken>,
    signals: UnboundedSender<ClipboardSignal>,
) {
    let generation = events.generation;
    let mut last_key: Option<ChangeKey> = None;
    let mut last_notice_for: Option<ChangeKey> = None;
    let mut baselined = false;
    let mut remote_shown = false;
    let mut unavailable_shown = false;
    let mut ticker = tokio::time::interval(DEVICE_POLL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await;

    loop {
        tokio::select! {
            _ = stop.changed() => break,
            _ = ticker.tick() => {}
        }
        let cycle = DeviceCycle {
            session: &session,
            clipboard_dir: &clipboard_dir,
            events: &events,
            stop: &stop,
            device_applied: &device_applied,
            host_sent: &host_sent,
            cancel: &cancel,
        };
        let snapshot = match pull_or_stop(&cycle, PullPolicy::AllPromised).await {
            Ok(snapshot) => snapshot,
            Err(PasteError::Cancelled) => break,
            Err(error @ PasteError::Disconnected) => {
                tracing::warn!("clipboard tunnel closed ({error}); asking the engine to reconnect");
                let _ = signals.send(ClipboardSignal::SessionLost { generation });
                break;
            }
            Err(error) => {
                tracing::debug!("clipboard device listing skipped: {error}");
                if !unavailable_shown {
                    unavailable_shown = true;
                    cycle.emit_notice("device_unavailable", NOTICE_DEVICE_LOCKED.into());
                }
                continue;
            }
        };
        unavailable_shown = false;
        if snapshot.remote {
            // Universal Clipboard content is unreadable until the phone copies
            // something new; report the state once per remote streak.
            if baselined && !remote_shown {
                remote_shown = true;
                cycle.emit_notice("device_remote", NOTICE_DEVICE_REMOTE.into());
            }
            continue;
        }
        remote_shown = false;
        let key = ChangeKey::of(&snapshot);
        if !baselined {
            // What the phone holds when monitoring starts is not a change. A
            // listing without a change ID and with content is not a safe
            // baseline: keep polling metadata only until a real ID appears.
            if snapshot.change.is_some() || snapshot.types().next().is_none() {
                last_key = key;
                baselined = true;
            }
            continue;
        }
        if let Some(key) = &key {
            if last_key.as_ref() == Some(key) {
                continue;
            }
            // A write made by this app comes back as a device listing; it is
            // already handled and must not be pulled back to the PC.
            if let ChangeKey::Change(change) = key {
                if echo_contains(&host_sent, &change_fingerprint(change)) {
                    last_key = Some(key.clone());
                    continue;
                }
            }
        }
        tracing::debug!("clipboard device listing: {}", snapshot.describe_listing());
        let result = process_listing(&cycle, snapshot).await;
        match result {
            DeviceResult::Synced { at } => {
                if let Some(mark) = at.or(key) {
                    last_key = Some(mark);
                }
                last_notice_for = None;
            }
            DeviceResult::Skip => {
                if let Some(mark) = key {
                    last_key = Some(mark);
                }
                last_notice_for = None;
            }
            DeviceResult::Retry => {}
            DeviceResult::Remote => {}
            DeviceResult::Notice { kind, message } => {
                if let Some(mark) = key {
                    if last_notice_for.as_ref() != Some(&mark) {
                        last_notice_for = Some(mark.clone());
                        cycle.emit_notice(kind, message);
                    }
                    last_key = Some(mark);
                }
            }
        }
    }
}

// ---- device path helpers ---------------------------------------------------

/// Maps an absolute device path into the temporary domain's real root.
/// Handles iOS's `/private` firmlink spelling and rejects traversal.
pub fn relative_to_temp_root(path: &str, root: &str) -> Option<String> {
    let root = root.trim_end_matches('/');
    if root.is_empty() {
        return None;
    }
    let candidates: [&str; 2] = [root, root.strip_prefix("/private").unwrap_or(root)];
    for candidate in candidates {
        let prefix = format!("{candidate}/");
        if let Some(rel) = path.strip_prefix(&prefix) {
            if is_safe_relative(rel) {
                return Some(rel.to_string());
            }
            return None;
        }
    }
    None
}

fn is_safe_relative(rel: &str) -> bool {
    if rel.is_empty() || rel.starts_with('/') || rel.contains('\0') {
        return false;
    }
    rel.split('/').all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_is_stable_and_distinct() {
        assert_eq!(fingerprint("halo"), fingerprint("halo"));
        assert_ne!(fingerprint("halo"), fingerprint("halo "));
        assert_ne!(fingerprint(""), fingerprint("a"));
    }

    #[test]
    fn files_fingerprint_is_order_sensitive() {
        let a = vec![PathBuf::from(r"C:\data\clipboard\a.txt")];
        let b = vec![
            PathBuf::from(r"C:\data\clipboard\a.txt"),
            PathBuf::from(r"C:\data\clipboard\b.txt"),
        ];
        let b_rev = vec![
            PathBuf::from(r"C:\data\clipboard\b.txt"),
            PathBuf::from(r"C:\data\clipboard\a.txt"),
        ];
        assert_eq!(files_fingerprint(&a), files_fingerprint(&a));
        assert_ne!(files_fingerprint(&a), files_fingerprint(&b));
        assert_ne!(files_fingerprint(&b), files_fingerprint(&b_rev));
    }

    #[test]
    fn echo_set_suppresses_within_window_only() {
        let mut set = EchoSet::new();
        let now = Instant::now();
        let fp = fingerprint("sent from pc");
        set.record(fp, now);
        assert!(set.contains(&fp, now + Duration::from_millis(500)));
        assert!(set.contains(&fp, now + Duration::from_millis(2999)));
        assert!(!set.contains(&fp, now + Duration::from_millis(3001)));
        assert!(!set.contains(&fingerprint("other"), now));
    }

    #[test]
    fn echo_set_prunes_expired_entries() {
        let mut set = EchoSet::new();
        let now = Instant::now();
        for i in 0..10 {
            set.record(fingerprint(&format!("item-{i}")), now);
        }
        assert_eq!(set.entries.len(), 10);
        set.contains(&fingerprint("x"), now + Duration::from_secs(4));
        assert!(set.entries.is_empty());
    }

    fn snapshot_with_change(count: i64) -> Snapshot {
        let mut metadata = plist::Dictionary::new();
        metadata.insert("changeCount".into(), plist::Value::from(count));
        metadata.insert("nonce".into(), plist::Value::from("n".to_string()));
        let mut board = plist::Dictionary::new();
        board.insert("metadata".into(), plist::Value::from(metadata));
        let mut reply = plist::Dictionary::new();
        reply.insert("pasteboard".into(), plist::Value::from(board));
        Snapshot::from_reply(plist::Value::from(reply)).expect("snapshot")
    }

    #[test]
    fn change_key_uses_change_id_then_signature_and_none_when_remote() {
        assert_eq!(ChangeKey::of(&Snapshot::default()), None);
        assert_eq!(ChangeKey::of(&Snapshot::remote()), None);
        assert_eq!(resolved_key(&Snapshot::default()), None);
        let a = snapshot_with_change(7);
        let b = snapshot_with_change(8);
        assert_eq!(
            ChangeKey::of(&a),
            Some(ChangeKey::Change(PasteboardChange {
                nonce: a.change.as_ref().and_then(|c| c.nonce.clone()),
                count: 7,
            }))
        );
        assert_ne!(ChangeKey::of(&a), ChangeKey::of(&b));
        assert_eq!(resolved_key(&a), ChangeKey::of(&a));
        assert_eq!(resolved_key(&Snapshot::remote()), None);
    }

    #[test]
    fn unique_local_names_stay_distinct_and_sanitized() {
        let mut used = Vec::new();
        let first = unique_local_name("laporan: akhir?.pdf", 0, &used);
        assert_eq!(first, "laporan_ akhir_.pdf");
        used.push(first);
        let second = unique_local_name("laporan: akhir?.pdf", 1, &used);
        assert_eq!(second, "2-laporan_ akhir_.pdf");
        assert!(!used.contains(&second));
        used.push(second.clone());
        let third = unique_local_name("2-laporan: akhir?.pdf", 2, &used);
        assert_ne!(third, second);
        assert!(!used.contains(&third));
        let reserved = unique_local_name("CON", 0, &[]);
        assert_eq!(reserved, "_CON.bin");
    }

    #[test]
    fn incoming_staging_dir_is_removed_on_drop_unless_kept() {
        let root = std::env::temp_dir().join(format!(
            "ifluent-clipboard-incoming-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let dropped = Incoming::create(&root).expect("create incoming");
        let dropped_dir = dropped.dir.clone();
        fs::write(dropped_dir.join("partial.bin"), b"partial").unwrap();
        assert!(dropped_dir.is_dir());
        drop(dropped);
        assert!(!dropped_dir.exists(), "aborted staging folder must be removed");

        let mut kept = Incoming::create(&root).expect("create incoming");
        let kept_dir = kept.dir.clone();
        fs::write(kept_dir.join("published.bin"), b"published").unwrap();
        kept.keep();
        drop(kept);
        assert!(
            kept_dir.join("published.bin").is_file(),
            "published staging folder stays for the clipboard"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn host_file_snapshot_rejects_size_changes_without_reading_beyond_expected() {
        let dir = std::env::temp_dir().join(format!(
            "ifluent-clipboard-snapshot-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("payload.bin");
        fs::write(&path, b"abcdefgh").unwrap();
        assert_eq!(read_host_file_snapshot(&path, 8).unwrap(), b"abcdefgh");
        // A file that grew since the metadata check is rejected (the read is
        // capped at expected + 1 instead of loading the whole file).
        assert!(read_host_file_snapshot(&path, 4).is_err());
        // A file that shrank does not silently deliver a short payload.
        assert!(read_host_file_snapshot(&path, 12).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unique_local_names_avoid_windows_case_and_sanitization_collisions() {
        let mut used = Vec::new();
        let upper = unique_local_name("Report.TXT", 0, &used);
        used.push(upper.clone());
        let lower = unique_local_name("report.txt", 1, &used);
        assert_eq!(lower, "2-report.txt");
        assert!(!local_name_collides(&lower, &used));
        used.push(lower);
        let sanitized = unique_local_name("Laporan: akhir?.pdf", 2, &used);
        used.push(sanitized);
        let duplicate = unique_local_name("Laporan? akhir*.pdf", 3, &used);
        assert_ne!(duplicate, used[2]);
        assert!(!local_name_collides(&duplicate, &used));
    }

    #[test]
    fn hex_encode_is_lowercase_and_padded() {
        assert_eq!(hex_encode(&[0x0a, 0xff, 0x00]), "0aff00");
    }

    #[test]
    fn cancel_token_uses_epochs() {
        let token = CancelToken::new();
        let snap = token.snapshot();
        assert!(!token.cancelled(snap));
        token.cancel();
        assert!(token.cancelled(snap));
        let next = token.snapshot();
        assert!(!token.cancelled(next));
    }

    #[test]
    fn file_url_decoding_handles_escapes_and_trailing_nul() {
        let path = "/private/var/mobile/Containers/Data/tmp/ifluent-1/foto ü 写真 #1.jpg";
        let url = "file:///private/var/mobile/Containers/Data/tmp/ifluent-1/foto%20%C3%BC%20%E5%86%99%E7%9C%9F%20%231.jpg";
        assert_eq!(parse_file_url(url.as_bytes()).as_deref(), Some(path));
        // NUL-tolerant like NSString UTF8 payloads.
        let mut raw = url.as_bytes().to_vec();
        raw.push(0);
        assert_eq!(parse_file_url(&raw).as_deref(), Some(path));
        assert_eq!(parse_file_url(b"https://example.com/file"), None);
        assert_eq!(parse_file_url(b"file://host/share/x"), None);
        assert_eq!(parse_file_url(b"file:///bad%zz"), None);
    }

    #[test]
    fn device_path_key_strips_private_prefix_only_for_paths() {
        assert_eq!(device_path_key("/private/var/mobile/x"), "/var/mobile/x");
        assert_eq!(device_path_key("/var/mobile/x"), "/var/mobile/x");
        assert_eq!(device_path_key("/private"), "/private");
        assert_eq!(device_path_key("/private/"), "/private/");
        assert_eq!(device_path_key("/privatefoo/var"), "/privatefoo/var");
        assert_eq!(
            fingerprint(device_path_key("/private/var/mobile/x")),
            fingerprint(device_path_key("/var/mobile/x"))
        );
    }

    #[test]
    fn relative_to_temp_root_handles_private_and_rejects_escape() {
        let root = "/private/var/mobile/Containers/Data/Application/ABC/tmp";
        assert_eq!(
            relative_to_temp_root("/private/var/mobile/Containers/Data/Application/ABC/tmp/a/b.txt", root).as_deref(),
            Some("a/b.txt")
        );
        assert_eq!(
            relative_to_temp_root("/var/mobile/Containers/Data/Application/ABC/tmp/c.txt", root).as_deref(),
            Some("c.txt")
        );
        assert_eq!(
            relative_to_temp_root("/private/var/mobile/Library/Mobile Documents/x.txt", root),
            None
        );
        assert_eq!(
            relative_to_temp_root("/private/var/mobile/Containers/Data/Application/ABC/tmp/../secret", root),
            None
        );
        assert_eq!(relative_to_temp_root(root, root), None);
    }

    #[test]
    fn change_fingerprint_tracks_count_and_nonce() {
        let base = PasteboardChange { nonce: None, count: 5 };
        let same = PasteboardChange { nonce: None, count: 5 };
        let next = PasteboardChange { nonce: None, count: 6 };
        let nonced = PasteboardChange {
            nonce: Some(vec![1, 2, 3]),
            count: 5,
        };
        assert_eq!(change_fingerprint(&base), change_fingerprint(&same));
        assert_ne!(change_fingerprint(&base), change_fingerprint(&next));
        assert_ne!(change_fingerprint(&base), change_fingerprint(&nonced));
    }
}
