pub mod ddi;
pub mod network;
pub mod tailscale;
pub mod usb;

use idevice::rsd::RsdHandshake;
use idevice::tcp::handle::AdapterHandle;
use serde::Serialize;

/// Human-readable name this computer sends to the iPhone in pair-setup and
/// device-info records. USB pairing, Wi-Fi and Tailscale must all use the
/// same value; `Settings::host_id` is an internal random UUID and must never
/// be published as `sendingHost`.
pub fn sending_host() -> String {
    std::env::var("COMPUTERNAME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "ifluent-remote".to_string())
}

/// Services the app cannot run without once a tunnel is up. They are
/// advertised by `remotepairingd` only when Developer Mode is on, the
/// Developer Disk Image is mounted and iOS is 27+.
pub const REQUIRED_SERVICES: &[&str] = &[
    "com.apple.coredevice.deviceinfo",
    "com.apple.coredevice.displayservice",
    "com.apple.coredevice.hid.indigo",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    Wifi,
    Tailscale,
    Usb,
}

impl Transport {
    pub fn label(self) -> &'static str {
        match self {
            Transport::Wifi => "Wi-Fi lokal",
            Transport::Tailscale => "Tailscale",
            Transport::Usb => "Kabel USB",
        }
    }
}

/// Why a connect attempt failed, which decides whether the engine retries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectFailure {
    /// Network/cable path failed or timed out. Retrying with backoff can work.
    Transient,
    /// The iPhone rejected the stored pairing record. Only re-pairing fixes it.
    PairingRejected,
    /// The tunnel is up but the device is not ready for CoreDevice: Developer
    /// Mode is off, iOS is too old, or the Developer Disk Image cannot be
    /// installed. Retrying on a timer cannot fix it.
    NotReady,
}

#[derive(Debug, Clone)]
pub struct ConnectError {
    pub kind: ConnectFailure,
    pub message: String,
}

impl ConnectError {
    pub fn transient(message: impl Into<String>) -> Self {
        Self {
            kind: ConnectFailure::Transient,
            message: message.into(),
        }
    }

    pub fn pairing_rejected(message: impl Into<String>) -> Self {
        Self {
            kind: ConnectFailure::PairingRejected,
            message: message.into(),
        }
    }

    pub fn not_ready(message: impl Into<String>) -> Self {
        Self {
            kind: ConnectFailure::NotReady,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// One live tunnel to the device. The userspace TCP stack adapter must stay
/// alive for as long as any service stream or UDP socket exists.
#[derive(Debug, Clone)]
pub struct Session {
    pub adapter: AdapterHandle,
    pub handshake: RsdHandshake,
}

impl Session {
    pub fn service_port(&self, name: &str) -> Option<u16> {
        self.handshake.services.get(name).map(|s| s.port)
    }

    /// REQUIRED_SERVICES that the device did not advertise on this tunnel.
    pub fn missing_core_services(&self) -> Vec<&'static str> {
        REQUIRED_SERVICES
            .iter()
            .copied()
            .filter(|name| self.service_port(name).is_none())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sending_host_is_trimmed_and_non_empty() {
        let host = sending_host();
        assert!(!host.is_empty());
        assert_eq!(host, host.trim());
    }

    #[test]
    fn connect_error_display_uses_message() {
        let e = ConnectError::pairing_rejected("ditolak");
        assert_eq!(e.kind, ConnectFailure::PairingRejected);
        assert_eq!(e.to_string(), "ditolak");
        let t = ConnectError::transient("timeout");
        assert_eq!(t.kind, ConnectFailure::Transient);
        assert_eq!(t.to_string(), "timeout");
    }
}
