use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::ptr;
use std::thread;
use std::time::Duration;

use sha2::{Digest, Sha256};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, SetLastError, ERROR_ALREADY_EXISTS, HANDLE,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::System::Ole::{CF_HDROP, CF_UNICODETEXT};
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Shell::{DragQueryFileW, HDROP};
use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn message_box_error(title: &str, text: &str) {
    let t = wide(title);
    let m = wide(text);
    unsafe {
        MessageBoxW(ptr::null_mut(), m.as_ptr(), t.as_ptr(), MB_OK | MB_ICONERROR);
    }
}

/// Named-mutex handle guarding one executable folder for the process lifetime.
#[derive(Debug)]
pub struct InstanceLock {
    handle: HANDLE,
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.handle);
        }
    }
}

/// Mutex name scoped to the session and to the canonical executable folder, so
/// portable copies in different folders can run side by side while two starts
/// from the same folder cannot share `data/`.
fn instance_mutex_name(exe_dir: &Path) -> String {
    let canonical = std::fs::canonicalize(exe_dir).unwrap_or_else(|_| exe_dir.to_path_buf());
    let key = canonical.to_string_lossy().to_lowercase();
    let digest = Sha256::digest(key.as_bytes());
    let mut hex = String::with_capacity(32);
    for byte in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    format!("Local\\iFluentRemote-{hex}")
}

/// Rejects a second instance from the same folder before it can touch `data/`.
/// Two instances would load/write settings, vault files, logs, pairing records
/// and iPhone sessions concurrently, which can corrupt state or open competing
/// remote sessions.
pub fn acquire_single_instance(exe_dir: &Path) -> Result<InstanceLock, String> {
    let name = instance_mutex_name(exe_dir);
    let wide_name: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        SetLastError(0);
    }
    let handle = unsafe { CreateMutexW(ptr::null(), 0, wide_name.as_ptr()) };
    if handle.is_null() {
        let code = unsafe { GetLastError() };
        return Err(format!(
            "Tidak bisa membuat pengunci aplikasi (kode {code}). Tutup aplikasi lain lalu coba lagi."
        ));
    }
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            CloseHandle(handle);
        }
        return Err(format!(
            "iFluent Remote sudah berjalan dari folder ini:\n{}\n\nTutup jendela yang sudah terbuka lalu jalankan lagi.",
            exe_dir.display()
        ));
    }
    Ok(InstanceLock { handle })
}

const OPEN_RETRIES: u32 = 8;
const OPEN_RETRY_WAIT: Duration = Duration::from_millis(15);

fn open_clipboard_retry() -> bool {
    for _ in 0..OPEN_RETRIES {
        // NULL owner: the clipboard is opened for the current task.
        if unsafe { OpenClipboard(ptr::null_mut()) } != 0 {
            return true;
        }
        thread::sleep(OPEN_RETRY_WAIT);
    }
    false
}

pub fn clipboard_sequence() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

/// True when the host clipboard currently holds one or more files.
pub fn clipboard_has_files() -> bool {
    unsafe { IsClipboardFormatAvailable(CF_HDROP as u32) != 0 }
}

/// True when a CF_UNICODETEXT payload is advertised, even if another process
/// currently holds the clipboard open.
pub fn clipboard_has_text() -> bool {
    unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT as u32) != 0 }
}

#[link(name = "kernel32")]
extern "system" {
    fn GlobalFree(hmem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
}

#[derive(Debug, PartialEq, Eq)]
pub enum ClipboardText {
    Text(String),
    TooLarge,
}

/// Decodes UTF-16 text up to the first NUL while enforcing a UTF-8 byte
/// budget. Returns None as soon as the text would exceed `max_bytes`, so a
/// huge clipboard payload is never fully copied into memory.
fn decode_text_within(units: &[u16], max_bytes: usize) -> Option<String> {
    let mut out = String::new();
    for decoded in char::decode_utf16(units.iter().copied().take_while(|&unit| unit != 0)) {
        let ch = decoded.unwrap_or(char::REPLACEMENT_CHARACTER);
        if out.len().saturating_add(ch.len_utf8()) > max_bytes {
            return None;
        }
        out.push(ch);
    }
    Some(out)
}

/// Reads CF_UNICODETEXT with a UTF-8 byte budget. Returns None when absent or
/// unreadable, and `TooLarge` when the text exceeds `max_bytes` without
/// copying it.
pub fn clipboard_read_text_limited(max_bytes: usize) -> Option<ClipboardText> {
    if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT as u32) == 0 } {
        return None;
    }
    if !open_clipboard_retry() {
        return None;
    }
    let result = (|| {
        let handle = unsafe { GetClipboardData(CF_UNICODETEXT as u32) };
        if handle.is_null() {
            return None;
        }
        let size = unsafe { GlobalSize(handle) };
        if size < 2 {
            return None;
        }
        let ptr = unsafe { GlobalLock(handle) } as *const u16;
        if ptr.is_null() {
            return None;
        }
        let units = size / 2;
        let slice = unsafe { std::slice::from_raw_parts(ptr, units) };
        let decoded = decode_text_within(slice, max_bytes)
            .map(ClipboardText::Text)
            .unwrap_or(ClipboardText::TooLarge);
        unsafe {
            GlobalUnlock(handle);
        }
        Some(decoded)
    })();
    unsafe {
        CloseClipboard();
    }
    result
}

/// Reads at most `max_units` UTF-16 code units from CF_UNICODETEXT. Field paste
/// uses this so a huge clipboard payload cannot be copied into memory just to
/// keep 4096 characters.
pub fn clipboard_read_text_bounded(max_units: usize) -> Option<String> {
    if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT as u32) == 0 } {
        return None;
    }
    if !open_clipboard_retry() {
        return None;
    }
    let result = (|| {
        let handle = unsafe { GetClipboardData(CF_UNICODETEXT as u32) };
        if handle.is_null() {
            return None;
        }
        let size = unsafe { GlobalSize(handle) };
        if size < 2 {
            return None;
        }
        let ptr = unsafe { GlobalLock(handle) } as *const u16;
        if ptr.is_null() {
            return None;
        }
        let units = size / 2;
        let slice = unsafe { std::slice::from_raw_parts(ptr, units) };
        let limit = units.min(max_units);
        let end = slice[..limit]
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(limit);
        let text = OsString::from_wide(&slice[..end]).to_string_lossy().into_owned();
        unsafe {
            GlobalUnlock(handle);
        }
        Some(text)
    })();
    unsafe {
        CloseClipboard();
    }
    result
}

/// Allocates a movable global block and copies `bytes` into it. Returns null
/// on failure with nothing allocated.
fn alloc_global_bytes(bytes: &[u8]) -> *mut std::ffi::c_void {
    unsafe {
        let handle = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1));
        if handle.is_null() {
            return ptr::null_mut();
        }
        let ptr = GlobalLock(handle) as *mut u8;
        if ptr.is_null() {
            GlobalFree(handle);
            return ptr::null_mut();
        }
        if !bytes.is_empty() {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        }
        GlobalUnlock(handle);
        handle
    }
}

/// Publishes `bytes` under `format`. The handle is allocated and filled before
/// the clipboard is opened and emptied, so a memory failure never destroys the
/// user's current clipboard contents.
fn set_clipboard_bytes(format: u32, bytes: &[u8]) -> bool {
    let handle = alloc_global_bytes(bytes);
    if handle.is_null() {
        return false;
    }
    if !open_clipboard_retry() {
        unsafe {
            GlobalFree(handle);
        }
        return false;
    }
    let ok = unsafe {
        if EmptyClipboard() == 0 || SetClipboardData(format, handle).is_null() {
            // Ownership stayed with us when SetClipboardData failed or never ran.
            GlobalFree(handle);
            false
        } else {
            true
        }
    };
    unsafe {
        CloseClipboard();
    }
    ok
}

/// Writes CF_UNICODETEXT. The system takes ownership of the allocated handle
/// only when SetClipboardData succeeds.
pub fn clipboard_write_text(text: &str) -> bool {
    let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let mut bytes = Vec::with_capacity(units.len() * std::mem::size_of::<u16>());
    for unit in units {
        bytes.extend_from_slice(&unit.to_ne_bytes());
    }
    set_clipboard_bytes(CF_UNICODETEXT as u32, &bytes)
}

const MAX_CLIPBOARD_FILES: u32 = 4096;

/// Reads CF_HDROP as a list of filesystem paths. `None` when the format is not
/// advertised or the clipboard cannot be opened; `Some(empty)` when the handle
/// lists nothing usable.
pub fn clipboard_read_files() -> Option<Vec<PathBuf>> {
    unsafe {
        if IsClipboardFormatAvailable(CF_HDROP as u32) == 0 {
            return None;
        }
    }
    if !open_clipboard_retry() {
        return None;
    }
    let result = (|| {
        let handle = unsafe { GetClipboardData(CF_HDROP as u32) };
        if handle.is_null() {
            return None;
        }
        let hdrop = handle as HDROP;
        let count = unsafe { DragQueryFileW(hdrop, u32::MAX, ptr::null_mut(), 0) };
        let count = count.min(MAX_CLIPBOARD_FILES);
        let mut out = Vec::with_capacity(count as usize);
        for i in 0..count {
            let len = unsafe { DragQueryFileW(hdrop, i, ptr::null_mut(), 0) };
            if len == 0 {
                continue;
            }
            let mut buf = vec![0u16; len as usize + 1];
            let wrote =
                unsafe { DragQueryFileW(hdrop, i, buf.as_mut_ptr(), buf.len() as u32) };
            if wrote == 0 {
                continue;
            }
            let path = PathBuf::from(OsString::from_wide(&buf[..wrote as usize]));
            if !path.as_os_str().is_empty() {
                out.push(path);
            }
        }
        Some(out)
    })();
    unsafe {
        CloseClipboard();
    }
    result
}

/// Writes CF_HDROP from a DROPFILES header plus a double-NUL-terminated UTF-16
/// path list. The system owns the handle once SetClipboardData succeeds.
pub fn clipboard_write_files(paths: &[PathBuf]) -> bool {
    if paths.is_empty() {
        return false;
    }
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&20u32.to_ne_bytes()); // pFiles: sizeof(DROPFILES)
    bytes.extend_from_slice(&0i32.to_ne_bytes()); // pt.x
    bytes.extend_from_slice(&0i32.to_ne_bytes()); // pt.y
    bytes.extend_from_slice(&0i32.to_ne_bytes()); // fNC
    bytes.extend_from_slice(&1i32.to_ne_bytes()); // fWide
    for path in paths {
        for unit in path.as_os_str().encode_wide() {
            bytes.extend_from_slice(&unit.to_ne_bytes());
        }
        bytes.extend_from_slice(&0u16.to_ne_bytes());
    }
    bytes.extend_from_slice(&0u16.to_ne_bytes());

    set_clipboard_bytes(CF_HDROP as u32, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    // The real clipboard is process-global; hold this across tests that touch it.
    static CLIPBOARD_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn instance_lock_rejects_second_holder_and_releases_on_drop() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("ifluent-instance-{stamp}"));
        std::fs::create_dir_all(&dir).unwrap();
        let first = acquire_single_instance(&dir).expect("first lock");
        let second = acquire_single_instance(&dir).expect_err("second instance rejected");
        assert!(second.contains("sudah berjalan"), "{second}");
        drop(first);
        let third = acquire_single_instance(&dir).expect("lock released after drop");
        drop(third);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn instance_mutex_name_is_folder_scoped_and_case_insensitive() {
        let a = Path::new(r"C:\Some\Folder");
        let b = Path::new(r"C:\Some\Other");
        // Non-existent paths fall back to the raw value; case folding and
        // hashing still keep different folders apart deterministically.
        let (na, nb) = (instance_mutex_name(a), instance_mutex_name(b));
        assert!(na.starts_with("Local\\iFluentRemote-"));
        assert_eq!(na.len(), "Local\\iFluentRemote-".len() + 32);
        assert_ne!(na, nb);
        assert_eq!(
            instance_mutex_name(Path::new(r"c:\some\folder")),
            na,
            "Windows paths compare case-insensitively"
        );
    }

    #[test]
    fn write_then_read_roundtrip() {
        // Touches the real Windows clipboard for the current test process.
        let _guard = CLIPBOARD_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let sample = "ifluent clipboard test - baris dua";
        if !clipboard_write_text(sample) {
            // Clipboard can be locked by another process in CI; not a code failure.
            return;
        }
        assert_eq!(
            clipboard_read_text_limited(usize::MAX),
            Some(ClipboardText::Text(sample.to_string()))
        );
        assert_eq!(clipboard_read_files(), None);
        let long = "abcdefghijklmnopqrstuvwxyz0123456789";
        if clipboard_write_text(long) {
            assert_eq!(
                clipboard_read_text_bounded(8).as_deref(),
                Some("abcdefgh")
            );
            assert_eq!(clipboard_read_text_bounded(0).as_deref(), Some(""));
            assert_eq!(
                clipboard_read_text_bounded(usize::MAX).as_deref(),
                Some(long)
            );
            assert_eq!(
                clipboard_read_text_limited(8),
                Some(ClipboardText::TooLarge)
            );
            assert_eq!(
                clipboard_read_text_limited(long.len()),
                Some(ClipboardText::Text(long.to_string()))
            );
        }
    }

    #[test]
    fn allocation_helper_copies_exact_bytes_and_failed_write_preserves_clipboard() {
        let bytes = b"ifluent-global-block";
        let handle = alloc_global_bytes(bytes);
        assert!(!handle.is_null());
        unsafe {
            assert!(GlobalSize(handle) >= bytes.len());
            let ptr = GlobalLock(handle) as *const u8;
            assert!(!ptr.is_null());
            assert_eq!(std::slice::from_raw_parts(ptr, bytes.len()), bytes);
            GlobalUnlock(handle);
            GlobalFree(handle);
        }

        let _guard = CLIPBOARD_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let sample = "ifluent keep clipboard";
        if !clipboard_write_text(sample) {
            return;
        }
        // A rejected write must leave the previous contents in place.
        assert!(!clipboard_write_files(&[]));
        assert_eq!(
            clipboard_read_text_limited(usize::MAX),
            Some(ClipboardText::Text(sample.to_string()))
        );
    }

    #[test]
    fn limited_text_decode_respects_utf8_budget_and_lossy_surrogates() {
        let units: Vec<u16> = "aé😀z\0tail".encode_utf16().collect();
        // Full text is 1 + 2 + 4 + 1 = 8 UTF-8 bytes; anything less rejects it.
        assert_eq!(decode_text_within(&units, 7), None);
        assert_eq!(decode_text_within(&units, 8), Some("aé😀z".to_string()));
        // Stops at the embedded NUL and never counts trailing bytes.
        assert_eq!(decode_text_within(&units, 100), Some("aé😀z".to_string()));
        // Unpaired surrogate becomes U+FFFD (3 UTF-8 bytes).
        assert_eq!(
            decode_text_within(&[0xD800, b'x' as u16], 4),
            Some("\u{FFFD}x".to_string())
        );
        assert_eq!(decode_text_within(&[0xD800, b'x' as u16], 3), None);
        assert_eq!(decode_text_within(&[0xD800], 2), None);
        assert_eq!(
            decode_text_within(&[0xD800], 3),
            Some("\u{FFFD}".to_string())
        );
    }

    #[test]
    fn files_roundtrip_keeps_order_and_unicode() {
        let _guard = CLIPBOARD_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let paths = vec![
            PathBuf::from(r"C:\data\clipboard\satu file.txt"),
            PathBuf::from(r"C:\data\clipboard\foto ü 写真.jpg"),
            PathBuf::from(r"C:\data\clipboard\ketiga.bin"),
        ];
        if !clipboard_write_files(&paths) {
            return;
        }
        assert_eq!(clipboard_read_files(), Some(paths));
        assert!(!clipboard_write_files(&[]));
    }
}
