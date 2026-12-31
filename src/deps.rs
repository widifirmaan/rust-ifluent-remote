//! Runtime dependency detection and first-launch installation.
//!
//! The executable carries its own Tailscale CLI (`src/device/tailscale.rs`) and
//! Developer Disk Image (`src/device/ddi.rs`). Two OS-level components cannot
//! be embedded because they install services, drivers and TUN adapters:
//!
//! - **Apple Mobile Device Support** provides `usbmuxd` on `127.0.0.1:27015`
//!   (`idevice::usbmuxd::DEFAULT_PORT`), required for USB pairing and USB
//!   tunnels. The winget package `Apple.AppleMobileDeviceSupport` is Apple's
//!   own MSI (`Apple Mobile Device Service`, `Apple Mobile Device USB Driver`);
//!   the Microsoft Store "Apple Devices" app (`9NP83LWLPZ9K`) is an alternative
//!   that runs its own muxer without installing AMDS (CopiaGo README/driver.rs).
//! - **Tailscale** installs the Windows service and TUN adapter the embedded
//!   CLI talks to (`Tailscale.Tailscale`). Login still requires the user; an
//!   unattended install cannot join a tailnet.
//!
//! Both packages are installed once at launch through winget when missing. A
//! failure (no winget, declined UAC, offline PC) is logged and never blocks the
//! app; the next launch retries automatically because detection is stateless.

use std::net::{SocketAddr, TcpStream};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use windows_sys::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_MANAGER_CONNECT,
    SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_STATUS,
};

const USBMUXD_PORT: u16 = 27015;
const USBMUXD_PROBE_TIMEOUT: Duration = Duration::from_millis(300);
const SERVICE_POLL_STEP: Duration = Duration::from_millis(250);
const INSTALL_TIMEOUT: Duration = Duration::from_secs(600);
const POST_INSTALL_ATTEMPTS: u32 = 10;
const POST_INSTALL_WAIT: Duration = Duration::from_secs(1);
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const APPLE_SERVICE: &str = "Apple Mobile Device Service";
const TAILSCALE_SERVICE: &str = "Tailscale";
const APPLE_PACKAGE_ID: &str = "Apple.AppleMobileDeviceSupport";
const TAILSCALE_PACKAGE_ID: &str = "Tailscale.Tailscale";
const WINGET_SOURCE: &str = "winget";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Prereq {
    AppleUsbmux,
    Tailscale,
}

impl Prereq {
    pub fn label(self) -> &'static str {
        match self {
            Prereq::AppleUsbmux => "Apple Mobile Device Support",
            Prereq::Tailscale => "Tailscale",
        }
    }

    pub fn package_id(self) -> &'static str {
        match self {
            Prereq::AppleUsbmux => APPLE_PACKAGE_ID,
            Prereq::Tailscale => TAILSCALE_PACKAGE_ID,
        }
    }
}

/// The packages winget must install, in order, for the given readiness flags.
pub fn missing_prerequisites(usbmux_ready: bool, tailscale_ready: bool) -> Vec<Prereq> {
    let mut missing = Vec::new();
    if !usbmux_ready {
        missing.push(Prereq::AppleUsbmux);
    }
    if !tailscale_ready {
        missing.push(Prereq::Tailscale);
    }
    missing
}

/// Arguments passed to `winget install` for a prerequisite. `--silent`,
/// `--accept-package-agreements`, `--accept-source-agreements` and
/// `--disable-interactivity` keep the first-launch install unattended; the
/// exact id and source pin prevent name collisions.
pub fn install_args(prereq: Prereq) -> Vec<String> {
    vec![
        "install".into(),
        "--id".into(),
        prereq.package_id().into(),
        "--exact".into(),
        "--source".into(),
        WINGET_SOURCE.into(),
        "--silent".into(),
        "--accept-package-agreements".into(),
        "--accept-source-agreements".into(),
        "--disable-interactivity".into(),
    ]
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Whether a Windows service exists and is currently running. Any SCM error
/// (no rights, unknown service) is reported as not running.
pub fn service_running(name: &str) -> bool {
    let name = wide(name);
    // SAFETY: both names are NUL-terminated; every handle returned non-null is
    // closed once before returning; SERVICE_STATUS is writable.
    unsafe {
        let manager = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if manager.is_null() {
            return false;
        }
        let service = OpenServiceW(manager, name.as_ptr(), SERVICE_QUERY_STATUS);
        if service.is_null() {
            CloseServiceHandle(manager);
            return false;
        }
        let mut status: SERVICE_STATUS = std::mem::zeroed();
        let ok = QueryServiceStatus(service, &mut status) != 0;
        CloseServiceHandle(service);
        CloseServiceHandle(manager);
        ok && status.dwCurrentState == SERVICE_RUNNING
    }
}

/// `usbmuxd` answers on the loopback port used by `idevice` (`DEFAULT_PORT`).
pub fn usbmuxd_port_open() -> bool {
    let Ok(addr) = format!("127.0.0.1:{USBMUXD_PORT}").parse::<SocketAddr>() else {
        return false;
    };
    TcpStream::connect_timeout(&addr, USBMUXD_PROBE_TIMEOUT).is_ok()
}

/// Ready when either the Apple Mobile Device Service is running or a muxer
/// already listens on 27015 (the Store Apple Devices app does not use AMDS).
pub fn usbmux_ready() -> bool {
    service_running(APPLE_SERVICE) || usbmuxd_port_open()
}

/// Ready when the Tailscale Windows service is running. Being logged in and
/// connected is checked separately by `device::tailscale::list_devices`.
pub fn tailscale_ready() -> bool {
    service_running(TAILSCALE_SERVICE)
}

/// Path to `winget.exe`: the per-user App Installer alias, then PATH. Returns
/// `None` on LTSC/trimmed systems where App Installer is absent.
pub fn winget_executable() -> Option<PathBuf> {
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let alias = PathBuf::from(local)
            .join("Microsoft")
            .join("WindowsApps")
            .join("winget.exe");
        if alias.is_file() {
            return Some(alias);
        }
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join("winget.exe"))
        .find(|candidate| candidate.is_file())
}

fn wait_for_exit(
    child: &mut std::process::Child,
    timeout: Duration,
) -> Result<std::process::ExitStatus, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(SERVICE_POLL_STEP),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("winget tidak selesai dalam {} detik", timeout.as_secs()));
            }
            Err(e) => return Err(format!("gagal menunggu winget: {e}")),
        }
    }
}

/// Installs one missing prerequisite through winget and waits, bounded, for it
/// to exit. The return value is only an exit-status check; callers verify
/// readiness separately because a fresh install may take time to start.
pub fn install(prereq: Prereq, winget: &PathBuf) -> Result<(), String> {
    let mut child = Command::new(winget)
        .args(install_args(prereq))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("gagal menjalankan winget untuk {}: {e}", prereq.label()))?;
    let status = wait_for_exit(&mut child, INSTALL_TIMEOUT)?;
    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "winget keluar dengan status {} saat memasang {}",
            status.code().map_or_else(|| "?".into(), |c| c.to_string()),
            prereq.label()
        ))
    }
}

fn prereq_ready(prereq: Prereq) -> bool {
    match prereq {
        Prereq::AppleUsbmux => usbmux_ready(),
        Prereq::Tailscale => tailscale_ready(),
    }
}

/// Detection + unattended install of anything missing. Returns the labels of
/// prerequisites that could not be made ready. Runs blocking; call from the
/// startup worker thread.
pub fn ensure_dependencies() -> Vec<String> {
    let missing = missing_prerequisites(usbmux_ready(), tailscale_ready());
    if missing.is_empty() {
        tracing::info!("dependensi sistem sudah siap (Apple usbmuxd + Tailscale)");
        return Vec::new();
    }
    let Some(winget) = winget_executable() else {
        let labels: Vec<&str> = missing.iter().map(|p| p.label()).collect();
        tracing::warn!(
            "winget tidak ditemukan; pasang manual: {}. Apple Devices (Microsoft Store 9NP83LWLPZ9K) atau iTunes untuk USB, Tailscale untuk remote non-Wi-Fi.",
            labels.join(", ")
        );
        return missing.iter().map(|p| p.label().to_string()).collect();
    };
    let mut failed = Vec::new();
    for prereq in missing {
        tracing::info!("memasang dependensi {} lewat winget...", prereq.label());
        match install(prereq, &winget) {
            Ok(()) => {
                let mut ready = false;
                for _ in 0..POST_INSTALL_ATTEMPTS {
                    if prereq_ready(prereq) {
                        ready = true;
                        break;
                    }
                    std::thread::sleep(POST_INSTALL_WAIT);
                }
                if ready {
                    tracing::info!("dependensi {} siap", prereq.label());
                } else {
                    tracing::warn!(
                        "{} selesai dipasang tetapi layanan belum terdeteksi aktif; coba restart atau periksa layanan Windows.",
                        prereq.label()
                    );
                }
            }
            Err(e) => {
                tracing::warn!("pemasangan dependensi gagal: {e}");
                failed.push(prereq.label().to_string());
            }
        }
    }
    failed
}

/// Starts the dependency check on a background thread so the first window
/// appears immediately. Failures stay in the log; the app keeps running.
pub fn spawn_auto_install() {
    let spawned = std::thread::Builder::new()
        .name("ifluent-deps".into())
        .spawn(|| {
            let _ = ensure_dependencies();
        });
    if let Err(e) = spawned {
        tracing::warn!("gagal memulai pemeriksaan dependensi: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_list_keeps_apple_before_tailscale() {
        assert!(missing_prerequisites(true, true).is_empty());
        assert_eq!(missing_prerequisites(false, true), vec![Prereq::AppleUsbmux]);
        assert_eq!(missing_prerequisites(true, false), vec![Prereq::Tailscale]);
        assert_eq!(
            missing_prerequisites(false, false),
            vec![Prereq::AppleUsbmux, Prereq::Tailscale]
        );
    }

    #[test]
    fn winget_arguments_are_unattended_and_exact() {
        for (prereq, id) in [
            (Prereq::AppleUsbmux, "Apple.AppleMobileDeviceSupport"),
            (Prereq::Tailscale, "Tailscale.Tailscale"),
        ] {
            let args = install_args(prereq);
            assert_eq!(args[0], "install");
            let id_at = args.iter().position(|a| a == "--id").unwrap();
            assert_eq!(args[id_at + 1], id);
            assert!(args.contains(&"--exact".to_string()));
            assert!(args.contains(&"--source".to_string()));
            assert!(args.contains(&"winget".to_string()));
            assert!(args.contains(&"--silent".to_string()));
            assert!(args.contains(&"--accept-package-agreements".to_string()));
            assert!(args.contains(&"--accept-source-agreements".to_string()));
            assert!(args.contains(&"--disable-interactivity".to_string()));
        }
    }
}
