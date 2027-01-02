use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use idevice::lockdown::LockdownClient;
use idevice::pairing_file::PairingFile;
use idevice::provider::IdeviceProvider;
use idevice::remote_pairing::{RemotePairingLockdownService, RpPairingFile};
use idevice::usbmuxd::{Connection, UsbmuxdAddr, UsbmuxdConnection, UsbmuxdDevice};
use idevice::{IdeviceError, IdeviceService};
use serde::Serialize;

use super::Session;

pub const PAIR_TIMEOUT: Duration = Duration::from_secs(180);
const DEVICE_POLL: Duration = Duration::from_millis(700);
const LOCKDOWN_TIMEOUT: Duration = Duration::from_secs(8);
const SAVE_RECORD_TIMEOUT: Duration = Duration::from_secs(6);
const RP_SERVICE_TIMEOUT: Duration = Duration::from_secs(12);
const RP_CONNECT_TIMEOUT: Duration = Duration::from_secs(25);
const USB_CONNECT_TIMEOUT: Duration = Duration::from_secs(14);
const WIFI_LOCKDOWN_TIMEOUT: Duration = Duration::from_secs(6);
const WIFI_LOCKDOWN_STEP_TIMEOUT: Duration = Duration::from_secs(4);
const WIFI_RP_STEP_TIMEOUT: Duration = Duration::from_secs(5);
const WIFI_LOCKDOWN_DOMAIN: &str = "com.apple.mobile.wireless_lockdown";

#[derive(Debug, Clone, Serialize)]
pub struct UsbDevice {
    pub udid: String,
    pub name: String,
}

/// Device facts read over USB lockdown before the wizard verifies readiness.
#[derive(Debug, Clone)]
pub struct DeviceState {
    pub product_version: Option<String>,
    pub developer_mode: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct PairedInfo {
    pub udid: String,
    pub device_name: String,
    pub product_type: String,
    pub product_version: Option<String>,
    pub developer_mode: Option<bool>,
    pub pair_record: Vec<u8>,
    pub rp_pairing: Vec<u8>,
}

/// Guidance derived from the values read off the device before media work.
/// Stream and Indigo HID need iOS 27+ with Developer Mode on (LOOP.md).
pub fn pairing_warnings(developer_mode: Option<bool>, product_version: Option<&str>) -> Vec<String> {
    let mut warnings = Vec::new();
    match developer_mode {
        Some(false) => warnings.push(
            "Developer Mode belum aktif. Di iPhone: Settings > Privacy & Security > Developer Mode, nyalakan lalu restart iPhone, dan periksa toggle UI Automation / remote control di Settings > Developer.".to_string(),
        ),
        None => warnings.push(
            "Status Developer Mode tidak terbaca. Pastikan Developer Mode aktif dan toggle UI Automation / remote control di Settings > Developer sudah menyala.".to_string(),
        ),
        Some(true) => {}
    }
    let major = product_version
        .and_then(|v| v.split('.').next())
        .and_then(|m| m.parse::<u32>().ok());
    match major {
        Some(m) if m < 27 => warnings.push(format!(
            "iOS {} terdeteksi. Stream layar dan input CoreDevice membutuhkan iOS 27 atau lebih baru.",
            product_version.unwrap_or("?")
        )),
        None => warnings.push(
            "Versi iOS tidak terbaca. Stream layar dan input CoreDevice membutuhkan iOS 27 atau lebih baru.".to_string(),
        ),
        Some(_) => {}
    }
    warnings
}

fn usbmux_error(e: IdeviceError) -> String {
    format!(
        "Layanan Apple Mobile Device (usbmuxd) tidak bisa dihubungi: {e}. Pasang \"Apple Devices\" dari Microsoft Store, lalu sambungkan iPhone dengan kabel USB."
    )
}

struct LockdownInfo {
    name: String,
    product_type: String,
    product_version: Option<String>,
    developer_mode: Option<bool>,
}

fn value_string(v: Option<plist::Value>) -> Option<String> {
    v.and_then(|v| v.as_string().map(str::to_string))
}

async fn lockdown_info(
    provider: &idevice::provider::UsbmuxdProvider,
    pair_record: Option<&[u8]>,
) -> Option<LockdownInfo> {
    let mut lockdown = LockdownClient::connect(provider).await.ok()?;
    // DeviceName is readable before pairing, but DeveloperModeStatus in the
    // com.apple.security.mac.amfi domain only answers inside a trusted
    // lockdown session. pymobiledevice3 always runs StartSession first
    // (lockdown.py::validate_pairing -> _handle_autopair).
    if let Some(bytes) = pair_record {
        match PairingFile::from_bytes(bytes) {
            Ok(pairing) => {
                if let Err(e) = lockdown.start_session(&pairing).await {
                    tracing::warn!("lockdown StartSession gagal: {e}");
                }
            }
            Err(e) => tracing::warn!("pair record tidak bisa diparse: {e}"),
        }
    }
    let name = value_string(lockdown.get_value(Some("DeviceName"), None).await.ok())
        .unwrap_or_else(|| "iPhone".to_string());
    let product_type =
        value_string(lockdown.get_value(Some("ProductType"), None).await.ok()).unwrap_or_default();
    let product_version = value_string(lockdown.get_value(Some("ProductVersion"), None).await.ok());
    let developer_mode = match lockdown
        .get_value(
            Some("DeveloperModeStatus"),
            Some("com.apple.security.mac.amfi"),
        )
        .await
    {
        Ok(v) => v.as_boolean(),
        Err(e) => {
            tracing::warn!("DeveloperModeStatus tidak terbaca: {e}");
            None
        }
    };
    Some(LockdownInfo {
        name,
        product_type,
        product_version,
        developer_mode,
    })
}

fn pick_device(devices: Vec<UsbmuxdDevice>, udid: Option<&str>) -> Option<UsbmuxdDevice> {
    let mut usb: Vec<UsbmuxdDevice> = devices
        .into_iter()
        .filter(|d| matches!(d.connection_type, Connection::Usb))
        .collect();
    match udid {
        Some(u) => usb.iter().position(|d| d.udid == u).map(|i| usb.swap_remove(i)),
        None => usb.into_iter().next(),
    }
}

/// One usbmuxd query for the wanted USB device. `Err` only for a usbmuxd
/// failure; an absent/other device is `Ok(None)`.
async fn find_usb_device(udid: Option<&str>) -> Result<Option<UsbmuxdDevice>, String> {
    let mut mux = tokio::time::timeout(LOCKDOWN_TIMEOUT, UsbmuxdConnection::default())
        .await
        .map_err(|_| "usbmuxd tidak menjawab. Pastikan layanan Apple Mobile Device berjalan.".to_string())?
        .map_err(usbmux_error)?;
    let devices = tokio::time::timeout(LOCKDOWN_TIMEOUT, mux.get_devices())
        .await
        .map_err(|_| "Daftar perangkat USB timeout.".to_string())?
        .map_err(|e| format!("Gagal membaca daftar perangkat USB: {e}"))?;
    Ok(pick_device(devices, udid))
}

async fn read_buid() -> String {
    let Ok(Ok(mut mux)) = tokio::time::timeout(LOCKDOWN_TIMEOUT, UsbmuxdConnection::default()).await
    else {
        return String::new();
    };
    match tokio::time::timeout(LOCKDOWN_TIMEOUT, mux.get_buid()).await {
        Ok(Ok(buid)) => buid,
        _ => String::new(),
    }
}

/// True when the paired iPhone is attached over USB right now. Any usbmuxd
/// failure (service absent, device unplugged) reads as "not attached".
pub async fn usb_present(udid: &str) -> bool {
    matches!(find_usb_device(Some(udid)).await, Ok(Some(_)))
}

/// Reads the Developer Mode toggle and iOS version from the paired iPhone over
/// USB lockdown. The device must be unlocked; `developer_mode == None` when
/// iOS did not expose the toggle.
pub async fn device_state(udid: &str, pair_record: &[u8]) -> Result<DeviceState, String> {
    let device = find_usb_device(Some(udid)).await?.ok_or_else(|| {
        "iPhone tidak terdeteksi lewat kabel USB. Sambungkan kabel, buka kunci layar iPhone, lalu periksa lagi."
            .to_string()
    })?;
    let provider = device.to_provider(UsbmuxdAddr::default(), "ifluent-remote");
    let info = tokio::time::timeout(
        LOCKDOWN_TIMEOUT,
        lockdown_info(&provider, Some(pair_record)),
    )
    .await
    .ok()
    .flatten()
    .ok_or_else(|| {
        "Status iPhone tidak bisa dibaca. Buka kunci layar iPhone lalu periksa lagi.".to_string()
    })?;
    Ok(DeviceState {
        product_version: info.product_version,
        developer_mode: info.developer_mode,
    })
}

/// Lists iPhones currently attached over USB. Requires usbmuxd.
pub async fn list_usb_devices() -> Result<Vec<UsbDevice>, String> {
    let mut mux = tokio::time::timeout(LOCKDOWN_TIMEOUT, UsbmuxdConnection::default())
        .await
        .map_err(|_| "usbmuxd tidak menjawab. Pastikan layanan Apple Mobile Device berjalan.".to_string())?
        .map_err(usbmux_error)?;
    let devices = tokio::time::timeout(LOCKDOWN_TIMEOUT, mux.get_devices())
        .await
        .map_err(|_| "Daftar perangkat USB timeout. Pastikan layanan Apple Mobile Device berjalan.".to_string())?
        .map_err(|e| format!("Gagal membaca daftar perangkat USB: {e}"))?;
    let mut out = Vec::new();
    for dev in devices {
        if !matches!(dev.connection_type, Connection::Usb) {
            continue;
        }
        let provider = dev.to_provider(UsbmuxdAddr::default(), "ifluent-remote");
        let name = match tokio::time::timeout(
            Duration::from_millis(1200),
            lockdown_info(&provider, None),
        )
        .await
        {
            Ok(Some(info)) => info.name,
            _ => "iPhone".to_string(),
        };
        out.push(UsbDevice {
            udid: dev.udid.clone(),
            name,
        });
    }
    Ok(out)
}

fn sleep_or_cancel(cancel: &AtomicBool, total: Duration) -> Result<(), String> {
    let mut waited = Duration::ZERO;
    while waited < total {
        if cancel.load(Ordering::Relaxed) {
            return Err("Pemasangan dibatalkan.".to_string());
        }
        let step = Duration::from_millis(90).min(total - waited);
        std::thread::sleep(step);
        waited += step;
    }
    if cancel.load(Ordering::Relaxed) {
        return Err("Pemasangan dibatalkan.".to_string());
    }
    Ok(())
}

async fn pause(cancel: &Arc<AtomicBool>, total: Duration) -> Result<(), String> {
    let cancel = cancel.clone();
    tokio::task::spawn_blocking(move || sleep_or_cancel(&cancel, total))
        .await
        .map_err(|e| format!("Tugas jeda pairing gagal: {e}"))?
}

fn pair_timeout_message(saw_device: bool) -> String {
    if saw_device {
        "Waktu pemasangan habis (3 menit). Pastikan layar iPhone terbuka, terkunci sudah dibuka, dan dialog Trust ditekan.".to_string()
    } else {
        "Waktu pemasangan habis (3 menit) dan iPhone tidak terdeteksi lewat USB. Sambungkan kabel, buka kunci iPhone, lalu coba lagi.".to_string()
    }
}

fn remote_pairing_service_error(e: &IdeviceError) -> String {
    match e {
        IdeviceError::ServiceNotFound
        | IdeviceError::DeveloperModeNotEnabled
        | IdeviceError::ImageNotMounted => {
            "Layanan Remote Pairing belum aktif. Di iPhone: Settings > Privacy & Security > Developer Mode, nyalakan lalu restart iPhone, buka kunci layar, dan sambungkan ulang kabel USB.".to_string()
        }
        other => format!("Layanan remotepairingdeviced tidak tersedia: {other}"),
    }
}

fn fresh_pairing_file(host_id: &str, sending_host: &str) -> RpPairingFile {
    // The iPhone keys its RPPairing record by this identifier. Deriving it
    // from the computer name makes every data/ folder on one PC (for example
    // the live app and an acceptance copy) overwrite the same trust record.
    // host_id is random per data/ folder and swapped on re-pair, so each
    // install keeps its own pairing while sendingHost stays human-readable.
    let mut pairing = RpPairingFile::generate(sending_host);
    pairing.identifier = host_id.to_string();
    pairing
}

/// Full USB pairing: lockdown pair (with Trust prompt), usbmuxd record save,
/// device info read, then RPPairing over the `remotepairingdeviced` lockdown
/// service. Returns the records the vault stores.
///
/// The whole flow tolerates real-world interruptions until `PAIR_TIMEOUT` or
/// cancellation: cable unplug/replug, device locked, Trust accepted later or
/// denied once, and transient lockdown drops. Every blocking step is bounded.
pub async fn pair<F>(
    host_id: &str,
    sending_host: &str,
    udid: Option<&str>,
    cancel: Arc<AtomicBool>,
    progress: F,
) -> Result<PairedInfo, String>
where
    F: Fn(&str, &str) + Send + Sync,
{
    progress("connecting", "Mencari iPhone lewat kabel USB...");
    let deadline = Instant::now() + PAIR_TIMEOUT;
    let mut saw_device = false;
    let mut announced_waiting = false;
    let mut announced_unlock = false;

    let (device, pair_file) = loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("Pemasangan dibatalkan.".to_string());
        }
        if Instant::now() >= deadline {
            return Err(pair_timeout_message(saw_device));
        }
        let device = match find_usb_device(udid).await? {
            Some(d) => d,
            None => {
                if saw_device || !announced_waiting {
                    announced_waiting = true;
                    progress(
                        "connecting",
                        if udid.is_some() {
                            "Menunggu iPhone yang dipilih tersambung lewat USB..."
                        } else {
                            "Tidak ada iPhone terdeteksi lewat USB. Sambungkan kabel dan buka kunci iPhone..."
                        },
                    );
                }
                pause(&cancel, DEVICE_POLL).await?;
                continue;
            }
        };
        saw_device = true;
        let provider = device.to_provider(UsbmuxdAddr::default(), "ifluent-remote");
        let buid = read_buid().await;

        let mut lockdown = match tokio::time::timeout(LOCKDOWN_TIMEOUT, LockdownClient::connect(&provider)).await {
            Ok(Ok(l)) => l,
            Ok(Err(e)) => {
                // Cable pulled, device rebooted or lockdown dropped: re-discover and retry.
                tracing::debug!("lockdown connect gagal saat pairing: {e}");
                paused_after_drop(&cancel, &progress, &mut announced_waiting).await?;
                continue;
            }
            Err(_) => {
                tracing::debug!("lockdown connect timeout saat pairing");
                paused_after_drop(&cancel, &progress, &mut announced_waiting).await?;
                continue;
            }
        };

        if !announced_waiting {
            announced_waiting = true;
        }
        progress(
            "waiting_trust",
            "Di iPhone: tekan \"Trust\" / \"Percayai\" pada dialog yang muncul, lalu masukkan kode sandi bila diminta.",
        );
        tracing::info!("lockdown pair dimulai untuk {}", device.udid);
        // Keep ONE Pair request alive on this connection and let idevice
        // resend the same request while iOS reports the Trust dialog pending.
        // Reconnecting with a fresh certificate on every pending poll used to
        // leave stale Trust dialogs on the iPhone that could pop up again
        // after pairing had already succeeded and the mirror was running.
        let pair_fut = lockdown.pair(host_id, buid, Some(sending_host));
        tokio::pin!(pair_fut);
        let outcome = loop {
            tokio::select! {
                biased;
                result = &mut pair_fut => break result,
                _ = tokio::time::sleep(Duration::from_millis(90)) => {
                    if cancel.load(Ordering::Relaxed) {
                        return Err("Pemasangan dibatalkan.".to_string());
                    }
                    if Instant::now() >= deadline {
                        return Err(pair_timeout_message(saw_device));
                    }
                }
            }
        };
        match outcome {
            Ok(pf) => {
                tracing::info!("lockdown pair diterima untuk {}", device.udid);
                break (device, pf);
            }
            Err(IdeviceError::UserDeniedPairing) => {
                tracing::info!("lockdown pair ditolak pengguna untuk {}", device.udid);
                announced_unlock = false;
                progress(
                    "waiting_trust",
                    "Trust ditolak atau dialog tertutup. Di iPhone: buka kunci layar, lalu tekan \"Trust\".",
                );
                pause(&cancel, Duration::from_millis(900)).await?;
            }
            Err(IdeviceError::PasswordProtected) | Err(IdeviceError::DeviceLocked) => {
                if !announced_unlock {
                    announced_unlock = true;
                    progress(
                        "waiting_unlock",
                        "iPhone terkunci. Buka kunci layar iPhone, lalu tekan \"Trust\" dan masukkan kode sandi.",
                    );
                }
                pause(&cancel, Duration::from_millis(900)).await?;
            }
            Err(e) => {
                // USB reset mid-pair: start over from device discovery.
                tracing::debug!("pair gagal untuk {}: {e}", device.udid);
                paused_after_drop(&cancel, &progress, &mut announced_waiting).await?;
            }
        }
    };

    let record = pair_file
        .serialize()
        .map_err(|e| format!("Gagal menyimpan pair record: {e}"))?;
    progress("saving", "Menyimpan pair record di usbmuxd dan data/ ...");
    let saved = save_record_until(&device.udid, record.clone(), &cancel, deadline).await?;
    if !saved {
        tracing::warn!("pair record tidak tersimpan di usbmuxd; record di data/ tetap dipakai untuk koneksi jaringan");
    }

    let info = tokio::time::timeout(
        LOCKDOWN_TIMEOUT,
        lockdown_info(&provider_of(&device), Some(&record)),
    )
    .await
    .unwrap_or_default();
    let (device_name, product_type, product_version, developer_mode) = match info {
        Some(i) => (i.name, i.product_type, i.product_version, i.developer_mode),
        None => ("iPhone".to_string(), String::new(), None, None),
    };

    if cancel.load(Ordering::Relaxed) {
        return Err("Pemasangan dibatalkan.".to_string());
    }
    progress("remote_pairing", "Menyiapkan Remote Pairing (RPPairing) lewat USB...");
    let service = match tokio::time::timeout(
        RP_SERVICE_TIMEOUT,
        RemotePairingLockdownService::connect(&provider_of(&device)),
    )
    .await
    {
        Ok(Ok(service)) => service,
        Ok(Err(e)) => return Err(remote_pairing_service_error(&e)),
        Err(_) => {
            return Err(
                "Layanan Remote Pairing tidak menjawab. Buka kunci iPhone, cabut dan sambungkan ulang kabel, lalu coba lagi."
                    .to_string(),
            )
        }
    };
    let rp_pairing = {
        let mut rpc = service
            .into_client(sending_host)
            .map_err(|e| format!("Gagal membuka kanal RPPairing: {e}"))?;
        let mut rpf = fresh_pairing_file(host_id, sending_host);
        match tokio::time::timeout(
            RP_CONNECT_TIMEOUT,
            rpc.connect(&mut rpf, async || "000000".to_string()),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                tracing::warn!("RPPairing lewat USB gagal untuk {}: {e}", device.udid);
                return Err(format!("RPPairing lewat USB gagal: {e}"));
            }
            Err(_) => {
                tracing::warn!("RPPairing lewat USB timeout untuk {}", device.udid);
                return Err(
                    "RPPairing tidak menjawab dalam 25 detik. Buka kunci iPhone, pastikan Developer Mode aktif, lalu pasangkan ulang."
                        .to_string(),
                )
            }
        }
        // Drop the pair-setup connection before reopening lockdown and the
        // RPPairing channel for Wi-Fi activation; keeping the old channel open
        // races remoted on iOS and used to leave the second verify hanging.
        rpf.to_bytes()
    };

    let provider = provider_of(&device);
    progress("wifi_enable", "Mengaktifkan Wi-Fi sync dan Remote Pairing di iPhone...");
    let (lockdown_ok, wifi_confirmed) =
        enable_wifi_over_usb(&provider, &rp_pairing, sending_host).await;
    if wifi_confirmed {
        tracing::info!(
            "Wi-Fi lockdown & Remote Pairing diaktifkan lewat USB untuk {}",
            device.udid
        );
    } else if lockdown_ok {
        tracing::warn!(
            "EnableWifiConnections tersimpan, tetapi validasi RPPairing lewat USB belum terkonfirmasi untuk {}",
            device.udid
        );
    } else {
        tracing::warn!(
            "aktivasi Wi-Fi lewat USB gagal untuk {}; koneksi USB tetap dipakai",
            device.udid
        );
    }

    Ok(PairedInfo {
        udid: device.udid,
        device_name,
        product_type,
        product_version,
        developer_mode,
        pair_record: record,
        rp_pairing,
    })
}

fn provider_of(device: &UsbmuxdDevice) -> idevice::provider::UsbmuxdProvider {
    device.to_provider(UsbmuxdAddr::default(), "ifluent-remote")
}

/// Enables iOS `com.apple.mobile.wireless_lockdown` (Wi-Fi sync required,
/// Wi-Fi debugging best-effort) over USB lockdown. Each step has its own
/// timeout and logs why it failed; a refusal never breaks the USB session.
async fn set_wifi_lockdown(
    provider: &idevice::provider::UsbmuxdProvider,
) -> bool {
    let step = async {
        let mut lockdown = tokio::time::timeout(
            WIFI_LOCKDOWN_STEP_TIMEOUT,
            LockdownClient::connect(provider),
        )
        .await
        .map_err(|_| "lockdown connect timeout".to_string())?
        .map_err(|e| format!("lockdown connect gagal: {e}"))?;
        let pairing = provider
            .get_pairing_file()
            .await
            .map_err(|e| format!("pair record tidak terbaca: {e}"))?;
        tokio::time::timeout(WIFI_LOCKDOWN_STEP_TIMEOUT, lockdown.start_session(&pairing))
            .await
            .map_err(|_| "lockdown start_session timeout".to_string())?
            .map_err(|e| format!("lockdown start_session gagal: {e}"))?;
        tokio::time::timeout(
            WIFI_LOCKDOWN_STEP_TIMEOUT,
            lockdown.set_value(
                "EnableWifiConnections",
                plist::Value::Boolean(true),
                Some(WIFI_LOCKDOWN_DOMAIN),
            ),
        )
        .await
        .map_err(|_| "EnableWifiConnections timeout".to_string())?
        .map_err(|e| format!("EnableWifiConnections ditolak: {e}"))?;
        // Debugging is optional; older iOS builds may not expose the key.
        match tokio::time::timeout(
            WIFI_LOCKDOWN_STEP_TIMEOUT,
            lockdown.set_value(
                "EnableWifiDebugging",
                plist::Value::Boolean(true),
                Some(WIFI_LOCKDOWN_DOMAIN),
            ),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::debug!("EnableWifiDebugging tidak didukung: {e}"),
            Err(_) => tracing::debug!("EnableWifiDebugging timeout"),
        }
        Ok::<(), String>(())
    };
    match tokio::time::timeout(WIFI_LOCKDOWN_TIMEOUT, step).await {
        Ok(Ok(())) => true,
        Ok(Err(e)) => {
            tracing::warn!("aktivasi Wi-Fi lockdown lewat USB gagal: {e}");
            false
        }
        Err(_) => {
            tracing::warn!("aktivasi Wi-Fi lockdown lewat USB timeout total");
            false
        }
    }
}

/// Runs pair-verify + validate for the saved RPPairing key over the USB
/// lockdown channel. This wakes `_remotepairing._tcp` on iOS. Returns whether
/// the saved key was accepted; transport/protocol errors are logged and false.
async fn validate_rp_over_usb(
    provider: &idevice::provider::UsbmuxdProvider,
    rp_bytes: &[u8],
    sending_host: &str,
) -> bool {
    let mut rpf = match RpPairingFile::from_bytes(rp_bytes) {
        Ok(rpf) => rpf,
        Err(e) => {
            tracing::warn!("RPPairing record tidak bisa dibaca untuk validasi USB: {e}");
            return false;
        }
    };
    let service = match tokio::time::timeout(
        WIFI_LOCKDOWN_STEP_TIMEOUT,
        RemotePairingLockdownService::connect(provider),
    )
    .await
    {
        Ok(Ok(service)) => service,
        Ok(Err(e)) => {
            tracing::warn!("RemotePairingLockdownService lewat USB gagal: {e}");
            return false;
        }
        Err(_) => {
            tracing::warn!("RemotePairingLockdownService lewat USB timeout");
            return false;
        }
    };
    let mut client = match service.into_client(sending_host) {
        Ok(client) => client,
        Err(e) => {
            tracing::warn!("kanal RPPairing lewat USB gagal: {e}");
            return false;
        }
    };
    match tokio::time::timeout(WIFI_RP_STEP_TIMEOUT, client.attempt_pair_verify()).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => {
            tracing::warn!("pair-verify RPPairing lewat USB gagal: {e}");
            return false;
        }
        Err(_) => {
            tracing::warn!("pair-verify RPPairing lewat USB timeout");
            return false;
        }
    }
    match tokio::time::timeout(
        WIFI_RP_STEP_TIMEOUT,
        client.validate_pairing(&mut rpf),
    )
    .await
    {
        Ok(Ok(())) => true,
        Ok(Err(e)) => {
            tracing::warn!("validate_pairing RPPairing lewat USB gagal: {e}");
            false
        }
        Err(_) => {
            tracing::warn!("validate_pairing RPPairing lewat USB timeout");
            false
        }
    }
}

/// Enables Wi-Fi lockdown and wakes the Remote Pairing listener over USB.
/// Returns `(lockdown_enabled, saved_key_confirmed)`. Best effort: a refusal
/// never breaks the USB session.
async fn enable_wifi_over_usb(
    provider: &idevice::provider::UsbmuxdProvider,
    rp_bytes: &[u8],
    sending_host: &str,
) -> (bool, bool) {
    let lockdown_ok = set_wifi_lockdown(provider).await;
    let wifi_confirmed = validate_rp_over_usb(provider, rp_bytes, sending_host).await;
    (lockdown_ok, wifi_confirmed)
}

/// Wakes Wi-Fi lockdown and the Remote Pairing Wi-Fi listener over USB for an
/// attached, already-paired iPhone. Returns whether iOS confirmed the saved
/// RPPairing key over USB. Never shows a pairing prompt.
pub async fn wake_wifi_over_usb(udid: &str, rp_bytes: &[u8], sending_host: &str) -> bool {
    let device = match find_usb_device(Some(udid)).await {
        Ok(Some(device)) => device,
        Ok(None) => {
            tracing::debug!("wake_wifi_over_usb: {} tidak terhubung lewat USB", udid);
            return false;
        }
        Err(e) => {
            tracing::warn!("wake_wifi_over_usb: pencarian USB gagal: {e}");
            return false;
        }
    };
    let provider = provider_of(&device);
    let (lockdown_ok, wifi_confirmed) =
        enable_wifi_over_usb(&provider, rp_bytes, sending_host).await;
    if !lockdown_ok || !wifi_confirmed {
        tracing::debug!(
            "wake_wifi_over_usb {}: lockdown={} confirmed={}",
            udid,
            lockdown_ok,
            wifi_confirmed
        );
    }
    wifi_confirmed
}

async fn paused_after_drop<F>(
    cancel: &Arc<AtomicBool>,
    progress: &F,
    announced_waiting: &mut bool,
) -> Result<(), String>
where
    F: Fn(&str, &str) + Send + Sync,
{
    *announced_waiting = true;
    progress(
        "connecting",
        "Koneksi USB terputus. Sambungkan kembali kabel iPhone dan jangan cabut sampai selesai...",
    );
    pause(cancel, Duration::from_millis(800)).await
}

/// Saves the pair record to usbmuxd, retrying through a cable blip or a
/// briefly busy daemon until the deadline. Returns whether it was saved.
async fn save_record_until(
    udid: &str,
    record: Vec<u8>,
    cancel: &Arc<AtomicBool>,
    deadline: Instant,
) -> Result<bool, String> {
    let mut last_err = String::new();
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("Pemasangan dibatalkan.".to_string());
        }
        if Instant::now() >= deadline {
            tracing::warn!("save_pair_record menyerah: {last_err}");
            return Ok(false);
        }
        let attempt = async {
            let mut mux = UsbmuxdConnection::default().await.map_err(|e| e.to_string())?;
            mux.save_pair_record(udid, record.clone())
                .await
                .map_err(|e| e.to_string())
        };
        match tokio::time::timeout(SAVE_RECORD_TIMEOUT, attempt).await {
            Ok(Ok(())) => return Ok(true),
            Ok(Err(e)) => last_err = e,
            Err(_) => last_err = "timeout".to_string(),
        }
        pause(cancel, Duration::from_millis(600)).await?;
    }
}

/// Opens a CoreDevice tunnel over the USB usbmuxd transport and performs the
/// RSD handshake through it.
pub async fn connect(udid: &str) -> Result<Session, String> {
    use idevice::core_device_proxy::CoreDeviceProxy;
    use idevice::rsd::RsdHandshake;

    let device = find_usb_device(Some(udid))
        .await?
        .ok_or_else(|| "iPhone tidak terhubung lewat kabel USB.".to_string())?;
    let provider = device.to_provider(UsbmuxdAddr::default(), "ifluent-remote");
    let proxy = tokio::time::timeout(USB_CONNECT_TIMEOUT, CoreDeviceProxy::connect(&provider))
        .await
        .map_err(|_| "CoreDeviceProxy lewat USB timeout.".to_string())?
        .map_err(|e| format!("CoreDeviceProxy gagal: {e}"))?;
    let rsd_port = proxy.tunnel_info().server_rsd_port;
    let adapter = proxy
        .create_software_tunnel()
        .map_err(|e| format!("Tunnel USB gagal dibuat: {e}"))?;
    let mut handle: idevice::tcp::handle::AdapterHandle = adapter.to_async_handle();
    let rsd_stream = tokio::time::timeout(USB_CONNECT_TIMEOUT, handle.connect(rsd_port))
        .await
        .map_err(|_| "Koneksi RSD lewat USB timeout.".to_string())?
        .map_err(|e| format!("RSD connect (USB) gagal: {e}"))?;
    let handshake = tokio::time::timeout(USB_CONNECT_TIMEOUT, RsdHandshake::new(rsd_stream))
        .await
        .map_err(|_| "RSD handshake lewat USB timeout.".to_string())?
        .map_err(|e| format!("RSD handshake (USB) gagal: {e}"))?;
    Ok(Session {
        adapter: handle,
        handshake,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(udid: &str, connection_type: Connection) -> UsbmuxdDevice {
        UsbmuxdDevice {
            connection_type,
            udid: udid.to_string(),
            device_id: 1,
        }
    }

    #[test]
    fn pick_device_filters_usb_and_matches_udid() {
        let devices = vec![
            dev("net-only", Connection::Network("127.0.0.1".parse().unwrap())),
            dev("wanted", Connection::Usb),
            dev("other", Connection::Usb),
        ];
        assert_eq!(pick_device(devices.clone(), Some("wanted")).unwrap().udid, "wanted");
        assert!(pick_device(devices.clone(), Some("net-only")).is_none());
        assert!(pick_device(devices, None).is_some());
    }

    #[test]
    fn warns_for_disabled_developer_mode_and_old_ios() {
        let w = pairing_warnings(Some(false), Some("26.4.1"));
        assert_eq!(w.len(), 2);
        assert!(w[0].contains("Developer Mode"));
        assert!(w[1].contains("iOS 26.4.1"));
    }

    #[test]
    fn silent_for_ios_27_with_developer_mode() {
        assert!(pairing_warnings(Some(true), Some("27.0")).is_empty());
        assert!(pairing_warnings(Some(true), Some("27.2.1")).is_empty());
    }

    #[test]
    fn warns_when_values_unreadable() {
        let w = pairing_warnings(None, None);
        assert_eq!(w.len(), 2);
        assert!(w[0].contains("tidak terbaca"));
        assert!(w[1].contains("27"));
    }

    #[test]
    fn missing_rp_service_maps_to_guidance() {
        assert!(remote_pairing_service_error(&IdeviceError::ServiceNotFound).contains("Developer Mode"));
        assert!(remote_pairing_service_error(&IdeviceError::DeveloperModeNotEnabled).contains("Developer Mode"));
        assert!(remote_pairing_service_error(&IdeviceError::ImageNotMounted).contains("Developer Mode"));
        assert!(remote_pairing_service_error(&IdeviceError::Timeout).contains("remotepairingdeviced"));
    }

    #[test]
    fn pairing_identifier_is_scoped_to_data_host_id() {
        let first = fresh_pairing_file("11111111-1111-4111-8111-111111111111", "BENCH-PC");
        let second = fresh_pairing_file("22222222-2222-4222-8222-222222222222", "BENCH-PC");
        assert_eq!(first.identifier, "11111111-1111-4111-8111-111111111111");
        assert_eq!(second.identifier, "22222222-2222-4222-8222-222222222222");
        assert_ne!(first.identifier, second.identifier);
        assert_ne!(first.public_key_bytes(), second.public_key_bytes());
        let reparsed = RpPairingFile::from_bytes(&first.to_bytes()).unwrap();
        assert_eq!(reparsed.identifier, first.identifier);
    }

    #[test]
    fn cancel_interrupts_sleep() {
        let cancel = AtomicBool::new(true);
        let err = sleep_or_cancel(&cancel, Duration::from_secs(5)).unwrap_err();
        assert!(err.contains("dibatalkan"));
        let cancel = AtomicBool::new(false);
        sleep_or_cancel(&cancel, Duration::from_millis(10)).unwrap();
    }
}
