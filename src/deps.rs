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
//! Both packages are installed once at launch through winget when missing.
//! winget is launched elevated (`runas`) so Windows shows the UAC prompt; if
//! the prompt is declined the install is retried every `UAC_RETRY_DELAY`
//! until it is approved, the prerequisite becomes ready, or the app exits.
//! Other failures (no winget, offline PC, winget non-zero exit, or an install
//! that finished while its service still failed to become ready) are logged,
//! reported once as a warning notice in the UI, and never block the app; the
//! next launch retries automatically because detection is stateless.

use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_CANCELLED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_MANAGER_CONNECT,
    SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_STATUS,
};
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, TerminateProcess, WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::{
    ShellExecuteExW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

const USBMUXD_PORT: u16 = 27015;
const USBMUXD_PROBE_TIMEOUT: Duration = Duration::from_millis(300);
const INSTALL_TIMEOUT: Duration = Duration::from_secs(600);
const POST_INSTALL_ATTEMPTS: u32 = 10;
const POST_INSTALL_WAIT: Duration = Duration::from_secs(1);
/// Pause between UAC prompts after the user pressed "No"; continuous retry
/// would otherwise stack consent dialogs faster than they can be dismissed.
const UAC_RETRY_DELAY: Duration = Duration::from_secs(2);
/// Log the first declined prompt and then at most once every this many
/// retries so a long refusal streak does not flood the log file.
const UAC_LOG_EVERY: u32 = 15;

/// Failure modes of one elevated winget attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallError {
    /// The user dismissed the UAC prompt (ShellExecuteExW `ERROR_CANCELLED`).
    /// The caller prompts again forever until the install is approved.
    UacDeclined,
    /// Any other launch error, timeout, or non-zero winget exit code.
    Failed(String),
}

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

/// Quotes one argument using the `CommandLineToArgvW` rules: backslashes
/// before a quote are doubled, and a trailing backslash run is doubled so the
/// closing quote is not escaped.
pub fn quote_arg(arg: &str) -> String {
    if arg.is_empty() {
        return "\"\"".into();
    }
    if !arg.contains([' ', '\t', '"']) {
        return arg.into();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                backslashes = 0;
                out.push(ch);
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

/// Single `lpParameters` string passed to elevated winget.
pub fn build_parameters(prereq: Prereq) -> String {
    install_args(prereq)
        .iter()
        .map(|a| quote_arg(a))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Maps the `GetLastError()` returned when `ShellExecuteExW` fails.
pub fn classify_shell_error(code: u32) -> InstallError {
    if code == ERROR_CANCELLED {
        InstallError::UacDeclined
    } else {
        InstallError::Failed(format!("ShellExecuteExW gagal (kode {code})"))
    }
}

/// Maps winget's process exit code (`None` means still running/unknown).
pub fn classify_exit_code(code: Option<u32>) -> Result<(), InstallError> {
    match code {
        Some(0) => Ok(()),
        Some(c) => Err(InstallError::Failed(format!("winget keluar dengan status {c}"))),
        None => Err(InstallError::Failed("kode keluar winget tidak tersedia".into())),
    }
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

/// Launches `winget install` elevated through `ShellExecuteExW` (`runas`, so
/// Windows shows the UAC consent dialog on the secure desktop), waits up to
/// `INSTALL_TIMEOUT` for it to exit, and checks its exit code. A declined UAC
/// prompt surfaces as `InstallError::UacDeclined`; callers retry it.
pub fn install_elevated(prereq: Prereq, winget: &Path) -> Result<(), InstallError> {
    let verb = wide("runas");
    let file = wide(&winget.to_string_lossy());
    let params = wide(&build_parameters(prereq));
    // SAFETY: SHELLEXECUTEINFOW is zero-initialized, cbSize is set, and all
    // string pointers reference live NUL-terminated buffers for the call.
    // hProcess (when non-null) is closed on every path below.
    unsafe {
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
        info.hwnd = std::ptr::null_mut();
        info.lpVerb = verb.as_ptr();
        info.lpFile = file.as_ptr();
        info.lpParameters = params.as_ptr();
        info.nShow = SW_HIDE;
        if ShellExecuteExW(&mut info) == 0 {
            let code = GetLastError();
            return Err(classify_shell_error(code));
        }
        if info.hProcess.is_null() {
            return Err(InstallError::Failed(format!(
                "proses winget untuk {} tidak mengembalikan handle",
                prereq.label()
            )));
        }
        let wait = WaitForSingleObject(info.hProcess, INSTALL_TIMEOUT.as_millis() as u32);
        if wait == WAIT_TIMEOUT {
            // Kill the timed-out installer before releasing the handle; leaving
            // an elevated winget running could still mutate the machine after
            // the app already reported failure.
            TerminateProcess(info.hProcess, 1);
            let _ = WaitForSingleObject(info.hProcess, 5_000);
            CloseHandle(info.hProcess);
            return Err(InstallError::Failed(format!(
                "winget untuk {} tidak selesai dalam {} detik",
                prereq.label(),
                INSTALL_TIMEOUT.as_secs()
            )));
        }
        if wait != WAIT_OBJECT_0 {
            CloseHandle(info.hProcess);
            return Err(InstallError::Failed(format!(
                "menunggu winget untuk {} gagal (kode tunggu {wait})",
                prereq.label()
            )));
        }
        let mut exit_code: u32 = 0;
        let got = GetExitCodeProcess(info.hProcess, &mut exit_code);
        CloseHandle(info.hProcess);
        if got == 0 {
            return Err(InstallError::Failed(format!(
                "kode keluar winget untuk {} tidak bisa dibaca",
                prereq.label()
            )));
        }
        classify_exit_code(Some(exit_code)).map_err(|e| match e {
            InstallError::Failed(message) => {
                InstallError::Failed(format!("{message} saat memasang {}", prereq.label()))
            }
            InstallError::UacDeclined => InstallError::UacDeclined,
        })
    }
}

fn prereq_ready(prereq: Prereq) -> bool {
    match prereq {
        Prereq::AppleUsbmux => usbmux_ready(),
        Prereq::Tailscale => tailscale_ready(),
    }
}

fn missing_for_launch(
    usbmux_ready: bool,
    tailscale_ready: bool,
    no_tail: bool,
) -> Vec<Prereq> {
    missing_prerequisites(usbmux_ready, no_tail || tailscale_ready)
}

/// Detection + unattended install of anything missing. Returns the labels of
/// prerequisites that could not be made ready. Runs blocking; call from the
/// startup worker thread. With `no_tail` (the `--no-tail` simulation) the
/// Tailscale prerequisite is skipped entirely, so simulating a logged-out PC
/// does not prompt to install Tailscale.
pub fn ensure_dependencies(no_tail: bool) -> Vec<String> {
    let missing = missing_for_launch(usbmux_ready(), tailscale_ready(), no_tail);
    if missing.is_empty() {
        if no_tail {
            tracing::info!("dependensi sistem sudah siap (Apple usbmuxd); Tailscale dilewati (--no-tail)");
        } else {
            tracing::info!("dependensi sistem sudah siap (Apple usbmuxd + Tailscale)");
        }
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
        if prereq_ready(prereq) {
            continue;
        }
        tracing::info!(
            "memasang dependensi {} lewat winget (minta izin UAC)...",
            prereq.label()
        );
        let mut declined_attempts: u32 = 0;
        let installed = loop {
            if prereq_ready(prereq) {
                break Ok(());
            }
            match install_elevated(prereq, &winget) {
                Ok(()) => break Ok(()),
                Err(InstallError::UacDeclined) => {
                    if declined_attempts.is_multiple_of(UAC_LOG_EVERY) {
                        tracing::info!(
                            "izin UAC ditolak untuk {}; menanyakan lagi tiap {} detik (percobaan {})",
                            prereq.label(),
                            UAC_RETRY_DELAY.as_secs(),
                            declined_attempts + 1
                        );
                    }
                    declined_attempts = declined_attempts.saturating_add(1);
                    std::thread::sleep(UAC_RETRY_DELAY);
                }
                Err(InstallError::Failed(message)) => break Err(message),
            }
        };
        match installed {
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
                    failed.push(prereq.label().to_string());
                }
            }
            Err(message) => {
                tracing::warn!("pemasangan dependensi {} gagal: {message}", prereq.label());
                failed.push(prereq.label().to_string());
            }
        }
    }
    failed
}

/// User-facing warning for prerequisites that could not be made ready. The
/// UI shows it once after startup so a PC without winget, an offline install
/// failure, or a service that stayed inactive is not silently stuck.
pub fn failure_notice(failed: &[String]) -> Option<String> {
    if failed.is_empty() {
        return None;
    }
    Some(format!(
        "Dependensi belum siap: {}. Pasang manual lalu buka ulang aplikasi.",
        failed.join(", ")
    ))
}

/// Starts the dependency check on a background thread so the first window
/// appears immediately. When any prerequisite cannot be made ready, the
/// callback runs on that worker thread with the failed labels; it must be
/// thread-safe because it typically emits a UI notice.
pub fn spawn_auto_install<F>(no_tail: bool, on_failed: F)
where
    F: FnOnce(Vec<String>) + Send + 'static,
{
    let callback = std::sync::Arc::new(std::sync::Mutex::new(Some(on_failed)));
    let worker_callback = callback.clone();
    let spawned = std::thread::Builder::new()
        .name("ifluent-deps".into())
        .spawn(move || {
            let failed = ensure_dependencies(no_tail);
            if !failed.is_empty() {
                let callback = worker_callback
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                if let Some(callback) = callback {
                    callback(failed);
                }
            }
        });
    if let Err(e) = spawned {
        tracing::warn!("gagal memulai pemeriksaan dependensi: {e}");
        let callback = callback
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(callback) = callback {
            callback(vec!["pemeriksaan dependensi".to_string()]);
        }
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
    fn no_tail_skips_tailscale_install_prerequisite() {
        assert!(missing_for_launch(true, false, true).is_empty());
        assert_eq!(missing_for_launch(false, false, true), vec![Prereq::AppleUsbmux]);
        assert_eq!(
            missing_for_launch(false, false, false),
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

    #[test]
    fn quoting_follows_windows_command_line_rules() {
        assert_eq!(quote_arg("plain"), "plain");
        assert_eq!(quote_arg(""), "\"\"");
        assert_eq!(quote_arg("C:\\Program Files\\App"), "\"C:\\Program Files\\App\"");
        assert_eq!(quote_arg("a\"b"), "\"a\\\"b\"");
        assert_eq!(quote_arg("C:\\dir with space\\"), "\"C:\\dir with space\\\\\"");
        assert_eq!(quote_arg("a\\\\\"b"), "\"a\\\\\\\\\\\"b\"");
    }

    #[test]
    fn parameters_keep_every_winget_flag() {
        for prereq in [Prereq::AppleUsbmux, Prereq::Tailscale] {
            let params = build_parameters(prereq);
            let tokens: Vec<&str> = params.split(' ').collect();
            let expected = install_args(prereq);
            assert_eq!(tokens.len(), expected.len());
            for (got, want) in tokens.iter().zip(expected.iter()) {
                assert_eq!(got.trim_matches('"'), want);
            }
        }
    }

    #[test]
    fn cancelled_uac_is_classified_for_retry() {
        assert_eq!(classify_shell_error(ERROR_CANCELLED), InstallError::UacDeclined);
        assert!(matches!(
            classify_shell_error(5),
            InstallError::Failed(_)
        ));
        assert_eq!(UAC_RETRY_DELAY, Duration::from_secs(2));
        assert_eq!(UAC_LOG_EVERY, 15);
    }

    #[test]
    fn failure_notice_is_silent_when_ready_and_names_every_failed_prereq() {
        assert_eq!(failure_notice(&[]), None);
        let message = failure_notice(&[
            "Apple Mobile Device Support".to_string(),
            "Tailscale".to_string(),
        ])
        .expect("failed prerequisites must warn");
        assert!(message.contains("Apple Mobile Device Support"));
        assert!(message.contains("Tailscale"));
        assert!(message.contains("Pasang manual"));
    }

    #[test]
    fn exit_codes_only_zero_is_success() {
        assert_eq!(classify_exit_code(Some(0)), Ok(()));
        assert!(matches!(classify_exit_code(Some(1)), Err(InstallError::Failed(_))));
        assert!(matches!(
            classify_exit_code(Some(0x8A15_0001)),
            Err(InstallError::Failed(_))
        ));
        assert!(matches!(classify_exit_code(None), Err(InstallError::Failed(_))));
    }
}
