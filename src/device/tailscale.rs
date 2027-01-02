//! Tailscale device discovery.
//!
//! The Windows CLI (`tailscale.exe`) is embedded in the executable and
//! unpacked under `data/tools/tailscale.exe` so the app does not depend on a
//! separate CLI install for listing peers. The Tailscale service and TUN
//! driver are still OS-installed components; the CLI talks to that daemon.
//! An installed CLI is used as a fallback if the embedded copy cannot be
//! unpacked (for example on a read-only folder).

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::watch;

/// Windows `CREATE_NO_WINDOW`: the CLI is a console program and must not flash
/// a console window behind the frameless UI.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Error returned for every Tailscale status query while the `--no-tail`
/// simulation flag is active; it never extracts or spawns the embedded CLI.
pub(crate) const NO_TAIL_SIMULATION_ERROR: &str = "Tailscale di PC ini belum login (NeedsLogin, simulasi --no-tail). Matikan flag --no-tail atau login ke Tailscale, lalu coba lagi.";

const EMBEDDED_CLI: &[u8] = include_bytes!("../vendor/tailscale.exe");
const EMBEDDED_CLI_NAME: &str = "tailscale.exe";
const EMBEDDED_CLI_SHA256: &str =
    "dae73755bb1344966e5ef299d70955e3e5e35ea2fd8963b9118d7003392850ae";

const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const STATUS_TIMEOUT: Duration = Duration::from_secs(12);

enum CliError {
    Cancelled,
    Timeout,
    Failed(String),
}

#[derive(Debug, Clone, Serialize)]
pub struct TailscaleDevice {
    pub hostname: String,
    pub dns_name: String,
    pub ip: String,
    pub online: bool,
    pub last_seen: String,
    pub os: String,
}

#[derive(Debug, Deserialize)]
struct StatusJson {
    #[serde(rename = "Self")]
    _self: Option<serde_json::Value>,
    /// Tailscale encodes an empty peer map as `"Peer": null` (for example
    /// before login), so the field must accept null as well as an object.
    #[serde(rename = "Peer", default)]
    peer: Option<HashMap<String, PeerJson>>,
    #[serde(rename = "BackendState", default)]
    backend_state: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PeerJson {
    #[serde(rename = "HostName", default)]
    host_name: String,
    #[serde(rename = "DNSName", default)]
    dns_name: String,
    #[serde(rename = "OS", default)]
    os: String,
    #[serde(rename = "TailscaleIPs", default)]
    tailscale_ips: Vec<String>,
    #[serde(rename = "Online", default)]
    online: bool,
    #[serde(rename = "LastSeen", default)]
    last_seen: String,
}

fn hex_lower(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0x0F) as usize] as char);
    }
    out
}

#[cfg(test)]
fn sha256_hex(bytes: &[u8]) -> String {
    hex_lower(&Sha256::digest(bytes))
}

fn embedded_cli_path(tools_dir: &Path) -> PathBuf {
    tools_dir.join(EMBEDDED_CLI_NAME)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EmbeddedCheck {
    Match,
    Mismatch,
    Cancelled,
}

const EMBEDDED_CHUNK: usize = 256 * 1024;
const TAILSCALE_CANCELLED: &str = "Tailscale scan dibatalkan.";

fn is_cancelled(cancel: Option<&watch::Receiver<bool>>) -> bool {
    cancel.is_some_and(|c| *c.borrow())
}

/// Hashes in fixed chunks instead of loading 17.8 MB into a Vec, so a cancel
/// request is observed between chunks instead of after the whole file.
fn check_embedded(path: &Path, cancel: Option<&watch::Receiver<bool>>) -> EmbeddedCheck {
    use std::io::Read as _;
    let Ok(mut file) = std::fs::File::open(path) else {
        return EmbeddedCheck::Mismatch;
    };
    let Ok(meta) = file.metadata() else {
        return EmbeddedCheck::Mismatch;
    };
    if meta.len() != EMBEDDED_CLI.len() as u64 {
        return EmbeddedCheck::Mismatch;
    }
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; EMBEDDED_CHUNK];
    loop {
        if is_cancelled(cancel) {
            return EmbeddedCheck::Cancelled;
        }
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(_) => return EmbeddedCheck::Mismatch,
        }
    }
    let digest = hasher.finalize();
    if hex_lower(digest.as_slice()) == EMBEDDED_CLI_SHA256 {
        EmbeddedCheck::Match
    } else {
        EmbeddedCheck::Mismatch
    }
}

fn file_matches_embedded(path: &Path) -> bool {
    check_embedded(path, None) == EmbeddedCheck::Match
}

/// Writes `bytes` in chunks, asking `cancelled` before each chunk. Returns
/// `Ok(false)` when the caller asked to stop, leaving whatever was written for
/// the caller to delete.
fn write_chunks(
    file: &mut std::fs::File,
    bytes: &[u8],
    chunk: usize,
    mut cancelled: impl FnMut() -> bool,
) -> std::io::Result<bool> {
    use std::io::Write as _;
    let mut off = 0usize;
    while off < bytes.len() {
        if cancelled() {
            return Ok(false);
        }
        let end = (off + chunk.max(1)).min(bytes.len());
        file.write_all(&bytes[off..end])?;
        off = end;
    }
    file.sync_all()?;
    Ok(true)
}

/// Writes the embedded CLI into `data/tools/` when missing or stale.
/// Only writes inside the provided tools directory.
#[cfg(test)]
pub fn ensure_embedded(tools_dir: &Path) -> Result<PathBuf, String> {
    ensure_embedded_inner(tools_dir, None)
}

fn ensure_embedded_inner(
    tools_dir: &Path,
    cancel: Option<&watch::Receiver<bool>>,
) -> Result<PathBuf, String> {
    if is_cancelled(cancel) {
        return Err(TAILSCALE_CANCELLED.to_string());
    }
    let target = embedded_cli_path(tools_dir);
    // Fast path outside the disk lock: hashing 17.8 MB must not stall a
    // re-pair wipe. If a wipe removes the file right after this check the
    // caller's spawn fails cleanly and the next scan extracts it again.
    match check_embedded(&target, cancel) {
        EmbeddedCheck::Match => return Ok(target),
        EmbeddedCheck::Cancelled => return Err(TAILSCALE_CANCELLED.to_string()),
        EmbeddedCheck::Mismatch => {}
    }
    // A background scan can still be unpacking when a re-pair wipe clears
    // data/; serialize with wipe_data so Windows never sees an open/locked file
    // removal error and the tree is left consistent.
    let _disk = crate::paths::lock_data_disk();
    if is_cancelled(cancel) {
        return Err(TAILSCALE_CANCELLED.to_string());
    }
    // Another scan may have extracted while this one waited for the lock.
    match check_embedded(&target, cancel) {
        EmbeddedCheck::Match => return Ok(target),
        EmbeddedCheck::Cancelled => return Err(TAILSCALE_CANCELLED.to_string()),
        EmbeddedCheck::Mismatch => {}
    }
    std::fs::create_dir_all(tools_dir).map_err(|e| {
        format!(
            "Tidak bisa membuat folder tools di data/tools: {e}\nPastikan folder aplikasi bisa ditulis."
        )
    })?;
    let tmp = tools_dir.join(format!("{EMBEDDED_CLI_NAME}.tmp"));
    if tmp.exists() {
        let _ = std::fs::remove_file(&tmp);
    }
    let write_result = (|| -> Result<bool, String> {
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp)
            .map_err(|e| {
                format!(
                    "Tidak bisa menulis {EMBEDDED_CLI_NAME} ke data/tools: {e}\nPastikan folder aplikasi bisa ditulis."
                )
            })?;
        write_chunks(&mut file, EMBEDDED_CLI, EMBEDDED_CHUNK, || {
            is_cancelled(cancel)
        })
        .map_err(|e| {
            format!(
                "Tidak bisa menulis {EMBEDDED_CLI_NAME} ke data/tools: {e}\nPastikan folder aplikasi bisa ditulis."
            )
        })
    })();
    match write_result {
        Ok(true) => {}
        Ok(false) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(TAILSCALE_CANCELLED.to_string());
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    }
    match check_embedded(&tmp, cancel) {
        EmbeddedCheck::Match => {}
        EmbeddedCheck::Cancelled => {
            let _ = std::fs::remove_file(&tmp);
            return Err(TAILSCALE_CANCELLED.to_string());
        }
        EmbeddedCheck::Mismatch => {
            let _ = std::fs::remove_file(&tmp);
            return Err("Salinan tailscale.exe hasil ekstrak tidak cocok dengan hash bawaan.".to_string());
        }
    }
    if is_cancelled(cancel) {
        let _ = std::fs::remove_file(&tmp);
        return Err(TAILSCALE_CANCELLED.to_string());
    }
    if let Err(rename_err) = std::fs::rename(&tmp, &target) {
        // A previous copy can be locked by a still-running status probe.
        if file_matches_embedded(&target) {
            let _ = std::fs::remove_file(&tmp);
            return Ok(target);
        }
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "Tidak bisa memasang tailscale.exe di data/tools: {rename_err}"
        ));
    }
    Ok(target)
}

fn installed_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(pf) = std::env::var("ProgramFiles") {
        out.push(PathBuf::from(&pf).join("Tailscale").join("tailscale.exe"));
    }
    if let Ok(pf86) = std::env::var("ProgramFiles(x86)") {
        out.push(PathBuf::from(&pf86).join("Tailscale").join("tailscale.exe"));
    }
    out
}

fn path_candidates() -> [&'static str; 2] {
    ["tailscale.exe", "tailscale"]
}

fn cli_command(bin: &Path) -> Command {
    let mut cmd = Command::new(bin);
    cmd.kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW);
    cmd
}

/// Runs one CLI invocation, draining both pipes while the child runs. On
/// cancellation or timeout the child is terminated and reaped before the
/// futures resolve, so a re-pair wipe can safely delete `data/tools/`.
async fn run_cli(
    bin: &Path,
    args: &[&str],
    timeout: Duration,
    cancel: &mut watch::Receiver<bool>,
) -> Result<std::process::Output, CliError> {
    if *cancel.borrow() {
        return Err(CliError::Cancelled);
    }
    let mut cmd = cli_command(bin);
    cmd.args(args);
    let mut child = cmd
        .spawn()
        .map_err(|e| CliError::Failed(e.to_string()))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_reader = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stdout {
            let _ = pipe.read_to_end(&mut buf).await;
        }
        buf
    });
    let err_reader = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stderr {
            let _ = pipe.read_to_end(&mut buf).await;
        }
        buf
    });
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    let status = tokio::select! {
        biased;
        _ = cancel.changed() => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            let _ = out_reader.await;
            let _ = err_reader.await;
            return Err(CliError::Cancelled);
        }
        _ = &mut deadline => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            let _ = out_reader.await;
            let _ = err_reader.await;
            return Err(CliError::Timeout);
        }
        status = child.wait() => status.map_err(|e| CliError::Failed(e.to_string()))?,
    };
    let stdout = out_reader.await.unwrap_or_default();
    let stderr = err_reader.await.unwrap_or_default();
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

async fn probe_works(bin: &Path, cancel: &mut watch::Receiver<bool>) -> bool {
    matches!(
        run_cli(bin, &["version"], PROBE_TIMEOUT, cancel).await,
        Ok(out) if out.status.success()
    )
}

fn is_usable_absolute(bin: &Path) -> bool {
    bin.is_file()
}

/// Prefers the embedded CLI unpacked under `data/tools/`, then an installed
/// Tailscale CLI. Never probes a binary without a timeout.
async fn find_binary(tools_dir: &Path, cancel: &mut watch::Receiver<bool>) -> Option<PathBuf> {
    if *cancel.borrow() {
        return None;
    }
    match ensure_embedded_inner(tools_dir, Some(cancel)) {
        Ok(embedded) => {
            if *cancel.borrow() {
                return None;
            }
            if is_usable_absolute(&embedded) {
                return Some(embedded);
            }
        }
        Err(e) if e == TAILSCALE_CANCELLED => return None,
        Err(_) => {}
    }
    for cand in installed_candidates() {
        if *cancel.borrow() {
            return None;
        }
        if is_usable_absolute(&cand) {
            return Some(cand);
        }
    }
    for name in path_candidates() {
        if *cancel.borrow() {
            return None;
        }
        let bin = Path::new(name);
        if probe_works(bin, cancel).await {
            return Some(bin.to_path_buf());
        }
    }
    None
}

async fn status_raw(
    tools_dir: &Path,
    cancel: &mut watch::Receiver<bool>,
    no_tail: bool,
) -> Result<String, String> {
    if *cancel.borrow() {
        return Err(TAILSCALE_CANCELLED.to_string());
    }
    if no_tail {
        return Err(NO_TAIL_SIMULATION_ERROR.to_string());
    }
    let bin = find_binary(tools_dir, cancel).await.ok_or_else(|| {
        if *cancel.borrow() {
            return TAILSCALE_CANCELLED.to_string();
        }
        "Tailscale CLI tidak ditemukan dan tidak bisa diekstrak ke data/tools. Pasang Tailscale untuk Windows, login, lalu muat ulang daftar perangkat."
            .to_string()
    })?;
    let output = run_cli(&bin, &["status", "--json"], STATUS_TIMEOUT, cancel)
        .await
        .map_err(|e| match e {
            CliError::Cancelled => TAILSCALE_CANCELLED.to_string(),
            CliError::Timeout => {
                "Tailscale tidak menjawab dalam 12 detik. Pastikan layanan Tailscale berjalan lalu coba lagi."
                    .to_string()
            }
            CliError::Failed(msg) => format!("Gagal menjalankan tailscale: {msg}"),
        })?;
    let raw = String::from_utf8_lossy(&output.stdout).into_owned();
    if output.status.success() {
        return Ok(raw);
    }
    // Some builds print a valid status document even on a non-zero exit (for
    // example when logged out). Prefer the specific backend reason over a
    // generic process failure whenever it is available.
    if let Ok(parsed) = parse_status_json(&raw) {
        check_backend(backend_state(&parsed))?;
    }
    let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
    Err(format!(
        "Tailscale tidak berjalan atau belum login{}. Jalankan Tailscale lalu coba lagi.",
        if err.is_empty() { String::new() } else { format!(": {err}") }
    ))
}

fn parse_status_json(raw: &str) -> Result<StatusJson, String> {
    serde_json::from_str(raw).map_err(|e| format!("Output tailscale status tidak bisa dibaca: {e}"))
}

fn backend_state(status: &StatusJson) -> &str {
    status.backend_state.as_deref().unwrap_or("").trim()
}

/// Every non-`Running` backend state is rejected even when the document still
/// carries a stale peer map, so a logged-out PC can never list or dial peers.
fn check_backend(state: &str) -> Result<(), String> {
    match state {
        "Running" => Ok(()),
        "NeedsLogin" => Err(
            "Tailscale di PC ini belum login (NeedsLogin). Buka aplikasi Tailscale di PC, login dengan akun yang sama seperti iPhone, lalu coba lagi."
                .to_string(),
        ),
        "NeedsMachineAuth" => Err(
            "PC ini belum disetujui di tailnet (NeedsMachineAuth). Setujui perangkat di konsol admin Tailscale, lalu coba lagi."
                .to_string(),
        ),
        "Stopped" => Err(
            "Tailscale sedang berhenti (Stopped). Jalankan Tailscale di PC ini lalu coba lagi."
                .to_string(),
        ),
        "Starting" => Err(
            "Tailscale sedang memulai (Starting). Tunggu beberapa detik lalu coba lagi.".to_string(),
        ),
        "NoState" => Err(
            "Tailscale belum siap atau belum login (NoState). Buka aplikasi Tailscale di PC, login, lalu coba lagi."
                .to_string(),
        ),
        "" => Err(
            "Tailscale belum login atau layanan di PC ini belum siap. Buka aplikasi Tailscale, login, lalu coba lagi."
                .to_string(),
        ),
        other => Err(format!(
            "Tailscale di PC ini belum siap (BackendState {other}). Jalankan dan login ke Tailscale, lalu coba lagi."
        )),
    }
}

fn parse_running_status(raw: &str) -> Result<StatusJson, String> {
    let parsed = parse_status_json(raw)?;
    check_backend(backend_state(&parsed))?;
    Ok(parsed)
}

fn ensure_ready_from_status(raw: &str) -> Result<(), String> {
    parse_running_status(raw).map(|_| ())
}

fn parse_status(raw: &str) -> Result<Vec<TailscaleDevice>, String> {
    devices_from_status(parse_running_status(raw)?)
}

fn devices_from_status(status: StatusJson) -> Result<Vec<TailscaleDevice>, String> {
    let mut devices: Vec<TailscaleDevice> = Vec::new();
    for peer in status.peer.unwrap_or_default().into_values() {
        let Some(ip) = peer
            .tailscale_ips
            .iter()
            .find(|s| s.parse::<IpAddr>().map(|a| a.is_ipv4()).unwrap_or(false))
            .or_else(|| {
                peer.tailscale_ips
                    .iter()
                    .find(|s| s.parse::<IpAddr>().is_ok())
            })
            .cloned()
        else {
            continue;
        };
        let hostname = if peer.host_name.is_empty() {
            peer.dns_name
                .trim_end_matches('.')
                .split('.')
                .next()
                .unwrap_or("Perangkat")
                .to_string()
        } else {
            peer.host_name
        };
        devices.push(TailscaleDevice {
            hostname,
            dns_name: peer.dns_name.trim_end_matches('.').to_string(),
            ip,
            online: peer.online,
            last_seen: peer.last_seen,
            os: peer.os,
        });
    }
    devices.sort_by(|a, b| {
        b.online
            .cmp(&a.online)
            .then_with(|| a.hostname.to_lowercase().cmp(&b.hostname.to_lowercase()))
    });
    if devices.is_empty() {
        return Err(
            "Tidak ada perangkat Tailscale di tailnet ini. Login ke Tailscale dengan akun yang sama, lalu muat ulang."
                .to_string(),
        );
    }
    Ok(devices)
}

/// Runs `tailscale status --json` and returns every peer sorted with online
/// devices first. Fails with an actionable message when the CLI is missing or
/// the backend is not running.
pub async fn list_devices(
    tools_dir: &Path,
    cancel: &mut watch::Receiver<bool>,
    no_tail: bool,
) -> Result<Vec<TailscaleDevice>, String> {
    let raw = status_raw(tools_dir, cancel, no_tail).await?;
    parse_status(&raw)
}

/// Verifies Tailscale on this PC is logged in and the backend is running
/// before opening a Tailscale transport, so a logged-out PC fails fast with an
/// actionable message instead of a generic network timeout.
pub async fn ensure_ready(
    tools_dir: &Path,
    cancel: &mut watch::Receiver<bool>,
    no_tail: bool,
) -> Result<(), String> {
    let raw = status_raw(tools_dir, cancel, no_tail).await?;
    ensure_ready_from_status(&raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    const SAMPLE: &str = r#"{
      "BackendState": "Running",
      "Self": {"HostName": "pc", "OS": "windows"},
      "Peer": {
        "key1": {"HostName": "iPhone-13", "DNSName": "iphone-13.tail123.ts.net.", "OS": "iOS",
                 "TailscaleIPs": ["fd7a:115c:a1e0::1", "100.101.102.103"], "Online": false, "LastSeen": "2026-12-01T00:00:00Z"},
        "key2": {"HostName": "iPhone-15", "DNSName": "iphone-15.tail123.ts.net.", "OS": "iOS",
                 "TailscaleIPs": ["100.101.102.104", "fd7a:115c:a1e0::2"], "Online": true, "LastSeen": "2026-12-30T00:00:00Z"},
        "key3": {"HostName": "Windows-PC", "DNSName": "windows-pc.tail123.ts.net.", "OS": "windows",
                 "TailscaleIPs": ["100.101.102.105"], "Online": true, "LastSeen": "2026-12-30T00:00:00Z"},
        "key4": {"HostName": "linux-box", "DNSName": "linux-box.tail123.ts.net.", "OS": "linux",
                 "TailscaleIPs": ["100.101.102.106"], "Online": true, "LastSeen": "2026-12-30T00:00:00Z"}
      }
    }"#;

    fn scratch(tag: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("ifluent-tailscale-{tag}-{stamp}"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn embedded_cli_has_expected_hash_and_pe_header() {
        assert_eq!(EMBEDDED_CLI.len(), 17_864_696);
        assert_eq!(sha256_hex(EMBEDDED_CLI), EMBEDDED_CLI_SHA256);
        assert_eq!(&EMBEDDED_CLI[..2], b"MZ");
    }

    #[test]
    fn extract_refreshes_missing_or_stale_copy() {
        let dir = scratch("extract");
        let target = ensure_embedded(&dir).unwrap();
        assert_eq!(target, dir.join("tailscale.exe"));
        assert!(file_matches_embedded(&target));
        std::fs::write(&target, b"stale").unwrap();
        let again = ensure_embedded(&dir).unwrap();
        assert!(file_matches_embedded(&again));
        assert!(!dir.join("tailscale.exe.tmp").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn lists_every_peer_and_prefers_ipv4_online_first() {
        let devices = parse_status(SAMPLE).unwrap();
        assert_eq!(devices.len(), 4);
        assert_eq!(devices[0].hostname, "iPhone-15");
        assert!(devices[0].online);
        assert_eq!(devices[0].ip, "100.101.102.104");
        assert_eq!(devices[1].hostname, "linux-box");
        assert_eq!(devices[2].hostname, "Windows-PC");
        assert_eq!(devices[3].hostname, "iPhone-13");
        assert_eq!(devices[3].dns_name, "iphone-13.tail123.ts.net");
        assert_eq!(devices[3].ip, "100.101.102.103");
        assert!(!devices[3].online);
    }

    #[test]
    fn reports_when_tailnet_has_no_peers() {
        let raw = r#"{"BackendState":"Running","Peer":{}}"#;
        let err = parse_status(raw).unwrap_err();
        assert!(err.contains("Tailscale"));
    }

    #[test]
    fn reports_non_running_backend() {
        let raw = r#"{"BackendState":"Stopped","Peer":{}}"#;
        let err = parse_status(raw).unwrap_err();
        assert!(err.contains("Stopped"));
    }

    #[test]
    fn accepts_null_peer_map_when_logged_out() {
        let raw = r#"{"BackendState":"NeedsLogin","AuthURL":"https://login.tailscale.com/a/abc","Peer":null}"#;
        let err = parse_status(raw).unwrap_err();
        assert!(err.contains("NeedsLogin"), "{err}");
        assert!(err.contains("belum login"), "{err}");
        assert!(!err.contains("tidak bisa dibaca"), "{err}");
        let err = ensure_ready_from_status(raw).unwrap_err();
        assert!(err.contains("NeedsLogin"), "{err}");
    }

    #[test]
    fn null_peer_map_while_running_reports_no_peers() {
        let raw = r#"{"BackendState":"Running","Peer":null}"#;
        let err = parse_status(raw).unwrap_err();
        assert!(err.contains("Tidak ada perangkat Tailscale"), "{err}");
    }

    #[test]
    fn stale_peers_cannot_pass_a_logged_out_or_stopped_backend() {
        for state in ["NeedsLogin", "NeedsMachineAuth", "Stopped", "Starting", "NoState"] {
            let raw = SAMPLE.replace("\"Running\"", &format!("\"{state}\""));
            let err = parse_status(&raw).unwrap_err();
            assert!(err.contains(state), "{state}: {err}");
            let err = ensure_ready_from_status(&raw).unwrap_err();
            assert!(err.contains(state), "{state}: {err}");
        }
    }

    #[test]
    fn backend_errors_are_specific_and_actionable() {
        let cases = [
            ("NeedsMachineAuth", "disetujui"),
            ("Stopped", "Jalankan Tailscale"),
            ("Starting", "Tunggu"),
            ("NoState", "belum login"),
            ("Unexpected", "Unexpected"),
        ];
        for (state, needle) in cases {
            let raw = format!(r#"{{"BackendState":"{state}","Peer":{{}}}}"#);
            let err = ensure_ready_from_status(&raw).unwrap_err();
            assert!(err.contains(state), "{state}: {err}");
            assert!(err.contains(needle), "{state}: {err}");
        }
        let err = ensure_ready_from_status(r#"{"Peer":{}}"#).unwrap_err();
        assert!(err.contains("belum login"), "{err}");
    }

    #[test]
    fn running_backend_is_ready_with_or_without_peers() {
        assert!(ensure_ready_from_status(r#"{"BackendState":"Running","Peer":{}}"#).is_ok());
        assert!(ensure_ready_from_status(r#"{"BackendState":"Running","Peer":null}"#).is_ok());
        assert!(ensure_ready_from_status(SAMPLE).is_ok());
    }

    #[tokio::test]
    async fn cancelled_list_devices_does_not_extract_or_spawn() {
        let dir = scratch("cancelled");
        let (_tx, mut rx) = watch::channel(true);
        let err = list_devices(&dir, &mut rx, false).await.unwrap_err();
        assert!(err.contains("dibatalkan"));
        assert!(!dir.join(EMBEDDED_CLI_NAME).exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn no_tail_simulates_logged_out_without_extracting_cli() {
        let dir = scratch("no-tail");
        let (_tx, mut rx) = watch::channel(false);
        let err = list_devices(&dir, &mut rx, true).await.unwrap_err();
        assert_eq!(err, NO_TAIL_SIMULATION_ERROR);
        assert!(err.contains("NeedsLogin"), "{err}");
        assert!(err.contains("--no-tail"), "{err}");
        let err = ensure_ready(&dir, &mut rx, true).await.unwrap_err();
        assert_eq!(err, NO_TAIL_SIMULATION_ERROR);
        assert!(!dir.join(EMBEDDED_CLI_NAME).exists());

        // Cancellation still wins over the simulation, matching real CLI paths.
        let (_tx, mut rx) = watch::channel(true);
        let err = ensure_ready(&dir, &mut rx, true).await.unwrap_err();
        assert!(err.contains("dibatalkan"), "{err}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cancelled_mid_write_removes_partial_temp() {
        let dir = scratch("cancel-write");
        let tmp = dir.join("partial.bin");
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp)
            .unwrap();
        // Cancel right after the second chunk so a partial temp file exists.
        let mut writes = 0usize;
        let completed = write_chunks(&mut file, &[7u8; 1024], 100, || {
            writes += 1;
            writes > 2
        })
        .unwrap();
        assert!(!completed);
        assert!(tmp.metadata().unwrap().len() > 0);
        std::fs::remove_file(&tmp).unwrap();
        assert!(!tmp.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cancelled_ensure_embedded_does_not_create_target() {
        let dir = scratch("cancel-inner");
        let (_tx, rx) = watch::channel(true);
        let err = ensure_embedded_inner(&dir, Some(&rx)).unwrap_err();
        assert!(err.contains("dibatalkan"), "{err}");
        assert!(!dir.join(EMBEDDED_CLI_NAME).exists());
        assert!(!dir.join(format!("{EMBEDDED_CLI_NAME}.tmp")).exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn tolerates_missing_ipv4_peer() {
        let raw = r#"{"BackendState":"Running","Peer":{"k":{"HostName":"iPhone","OS":"iOS","TailscaleIPs":["fd7a::1"],"Online":true}}}"#;
        let devices = parse_status(raw).unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].ip, "fd7a::1");
    }

    #[tokio::test]
    async fn cancelled_ensure_ready_does_not_extract_or_spawn() {
        let dir = scratch("ready-cancelled");
        let (_tx, mut rx) = watch::channel(true);
        let err = ensure_ready(&dir, &mut rx, false).await.unwrap_err();
        assert!(err.contains("dibatalkan"));
        assert!(!dir.join(EMBEDDED_CLI_NAME).exists());
        let _ = std::fs::remove_dir_all(dir);
    }
}
