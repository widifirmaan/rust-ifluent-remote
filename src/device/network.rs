use std::collections::HashSet;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV6, UdpSocket as StdUdpSocket};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use idevice::lockdown::LockdownClient;
use idevice::pairing_file::PairingFile;
use idevice::provider::IdeviceProvider;
use idevice::remote_pairing::errors::RemotePairingError;
use idevice::remote_pairing::{
    connect_tls_psk_tunnel_native, RemotePairingClient, RemotePairingLockdownService, RpPairingFile,
    RpPairingSocket,
};
use idevice::rsd::RsdHandshake;
use idevice::services::core_device_proxy::CoreDeviceProxy;
use idevice::tcp::adapter::Adapter;
use idevice::{Idevice, IdeviceError, IdeviceService};
use mdns_sd::{ScopedIp, ServiceDaemon, ServiceEvent};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use super::{ConnectError, ConnectFailure, Session};

pub const SERVICE_TYPE: &str = "_remotepairing._tcp.local.";
pub const REMOTE_PAIRING_PORT: u16 = 49152;
const LOCKDOWN_PORT: u16 = 62078;
const MDNS_PORT: u16 = 5353;
const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(12);
const MDNS_BROWSE_TIMEOUT: Duration = Duration::from_secs(2);
const UNICAST_QUERY_TIMEOUT: Duration = Duration::from_millis(900);
const HOST_PROBE_TIMEOUT: Duration = Duration::from_millis(600);
const LOCKDOWN_PROBE_TIMEOUT: Duration = Duration::from_millis(1200);
const SCAN_PROBE_TIMEOUT: Duration = Duration::from_millis(350);
const SCAN_CONCURRENCY: usize = 48;
const RP_LOCKDOWN_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const RP_REPLY_TIMEOUT: Duration = Duration::from_secs(4);
const TLS_PSK_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct Discovered {
    pub host: String,
    pub port: u16,
    pub addrs: Vec<SocketAddr>,
}

enum DirectFailure {
    Rejected(String),
    Transient(String),
}

/// TCP dialer to a specific iPhone IP. Unlike `idevice::provider::TcpProvider`
/// every connection is bounded and sets `TCP_NODELAY`; pairing records come
/// from `data/` because there is no usbmuxd over direct Wi-Fi.
#[derive(Debug, Clone)]
struct DirectWifiTcpProvider {
    addr: IpAddr,
    pairing_file: PairingFile,
    label: String,
    connect_timeout: Duration,
}

impl IdeviceProvider for DirectWifiTcpProvider {
    fn connect(
        &self,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = Result<Idevice, IdeviceError>> + Send>> {
        let addr = self.addr;
        let label = self.label.clone();
        let timeout = self.connect_timeout;
        Box::pin(async move {
            let sock = SocketAddr::new(addr, port);
            let stream = tokio::time::timeout(timeout, TcpStream::connect(sock))
                .await
                .map_err(|_| {
                    IdeviceError::Socket(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("TCP connect timeout: {sock}"),
                    ))
                })??;
            let _ = stream.set_nodelay(true);
            Ok(Idevice::new(Box::new(stream), label))
        })
    }

    fn label(&self) -> &str {
        &self.label
    }

    fn get_pairing_file(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<PairingFile, IdeviceError>> + Send>> {
        let pairing_file = self.pairing_file.clone();
        Box::pin(async move { Ok(pairing_file) })
    }
}

fn scoped_to_socket(ip: &ScopedIp, port: u16) -> Option<SocketAddr> {
    match ip {
        ScopedIp::V4(v4) => Some(SocketAddr::new(IpAddr::V4(*v4.addr()), port)),
        ScopedIp::V6(v6) => {
            let addr = *v6.addr();
            let scope = if addr.is_unicast_link_local() {
                v6.scope_id().index
            } else {
                0
            };
            Some(SocketAddr::V6(SocketAddrV6::new(addr, port, 0, scope)))
        }
        _ => None,
    }
}

/// Browses `_remotepairing._tcp.local.` for `timeout` and returns resolved
/// services (deduplicated by fullname). Blocking; call from spawn_blocking.
pub fn browse_blocking(timeout: Duration) -> Result<Vec<Discovered>, String> {
    let daemon = ServiceDaemon::new().map_err(|e| format!("mDNS daemon gagal dimulai: {e}"))?;
    let receiver = daemon
        .browse(SERVICE_TYPE)
        .map_err(|e| format!("mDNS browse gagal: {e}"))?;
    let deadline = Instant::now() + timeout;
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<Discovered> = Vec::new();
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match receiver.recv_timeout(remaining.min(Duration::from_millis(250))) {
            Ok(ServiceEvent::ServiceResolved(info)) => {
                if seen.insert(info.get_fullname().to_string()) {
                    let port = info.get_port();
                    let addrs: Vec<SocketAddr> = info
                        .get_addresses()
                        .iter()
                        .filter_map(|ip| scoped_to_socket(ip, port))
                        .collect();
                    out.push(Discovered {
                        host: info.get_hostname().trim_end_matches('.').to_string(),
                        port,
                        addrs,
                    });
                }
            }
            Ok(_) => {}
            Err(mdns_sd::RecvTimeoutError::Timeout) => {
                // Timeout slice elapsed; loop checks the overall deadline.
            }
            Err(mdns_sd::RecvTimeoutError::Disconnected) => {
                // Daemon shut down; no more events can arrive.
                break;
            }
        }
    }
    let _ = daemon.stop_browse(SERVICE_TYPE);
    let _ = daemon.shutdown();
    Ok(out)
}

fn encode_dns_name(name: &str, out: &mut Vec<u8>) {
    for label in name.trim_end_matches('.').split('.').filter(|l| !l.is_empty()) {
        let bytes = label.as_bytes();
        let len = bytes.len().min(63);
        out.push(len as u8);
        out.extend_from_slice(&bytes[..len]);
    }
    out.push(0);
}

/// RFC 6762 one-shot unicast-response (`QU`) PTR query. Routers and Windows
/// firewall rules often drop LAN multicast to 224.0.0.251:5353; unicast to the
/// iPhone's own IP still resolves the live ephemeral Remote Pairing port.
fn build_ptr_query(name: &str) -> Vec<u8> {
    let mut query = vec![0u8; 12];
    query[5] = 1; // QDCOUNT = 1
    encode_dns_name(name, &mut query);
    query.extend_from_slice(&12u16.to_be_bytes()); // QTYPE = PTR
    query.extend_from_slice(&0x8001u16.to_be_bytes()); // QCLASS = IN | QU
    query
}

fn skip_dns_name(packet: &[u8], mut off: usize) -> Option<usize> {
    let mut steps = 0usize;
    loop {
        steps += 1;
        if steps > 128 || off >= packet.len() {
            return None;
        }
        let len = packet[off];
        if len == 0 {
            return Some(off + 1);
        }
        if len & 0xC0 == 0xC0 {
            if off + 1 >= packet.len() {
                return None;
            }
            return Some(off + 2);
        }
        if len & 0xC0 != 0 {
            return None;
        }
        off = off.checked_add(1 + len as usize)?;
        if off > packet.len() {
            return None;
        }
    }
}

fn parse_mdns_srv_port(packet: &[u8]) -> Option<u16> {
    if packet.len() < 12 {
        return None;
    }
    let qdcount = u16::from_be_bytes([packet[4], packet[5]]) as usize;
    let ancount = u16::from_be_bytes([packet[6], packet[7]]) as usize;
    let nscount = u16::from_be_bytes([packet[8], packet[9]]) as usize;
    let arcount = u16::from_be_bytes([packet[10], packet[11]]) as usize;
    let mut off = 12usize;
    for _ in 0..qdcount {
        off = skip_dns_name(packet, off)?;
        off = off.checked_add(4)?;
        if off > packet.len() {
            return None;
        }
    }
    let records = ancount.checked_add(nscount)?.checked_add(arcount)?;
    for _ in 0..records {
        off = skip_dns_name(packet, off)?;
        if off + 10 > packet.len() {
            return None;
        }
        let rtype = u16::from_be_bytes([packet[off], packet[off + 1]]);
        let rdlen = u16::from_be_bytes([packet[off + 8], packet[off + 9]]) as usize;
        off += 10;
        if off + rdlen > packet.len() {
            return None;
        }
        if rtype == 33 && rdlen >= 6 {
            let port = u16::from_be_bytes([packet[off + 4], packet[off + 5]]);
            if port != 0 {
                return Some(port);
            }
        }
        off += rdlen;
    }
    None
}

async fn query_unicast_rp_port(ip: IpAddr, timeout: Duration) -> Option<u16> {
    let bind: SocketAddr = match ip {
        IpAddr::V4(_) => SocketAddr::from(([0, 0, 0, 0], 0)),
        IpAddr::V6(_) => SocketAddr::from(([0u16; 8], 0)),
    };
    let sock = UdpSocket::bind(bind).await.ok()?;
    let query = build_ptr_query(SERVICE_TYPE);
    sock.send_to(&query, SocketAddr::new(ip, MDNS_PORT)).await.ok()?;
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 4096];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        match tokio::time::timeout(remaining, sock.recv_from(&mut buf)).await {
            Ok(Ok((n, from))) if from.ip() == ip => {
                if let Some(port) = parse_mdns_srv_port(&buf[..n]) {
                    return Some(port);
                }
            }
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                // A transient ICMP/port-unreachable on a connected/unconnected
                // UDP socket can surface as a per-call error. Keep listening
                // until the deadline instead of failing the whole probe.
                tracing::debug!("mDNS unicast query ke {ip} gagal sementara: {e}");
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            Err(_) => return None,
        }
    }
}

/// IPv4 of the interface carrying the default route. A UDP `connect` performs
/// only a route lookup; no packet leaves the machine.
pub fn local_ipv4() -> Option<Ipv4Addr> {
    let sock = StdUdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    match sock.local_addr().ok()? {
        SocketAddr::V4(v4) => Some(*v4.ip()),
        _ => None,
    }
}

fn scan_hosts(local: Ipv4Addr) -> Vec<Ipv4Addr> {
    let [a, b, c, _] = local.octets();
    (1..=254u8)
        .map(|last| Ipv4Addr::new(a, b, c, last))
        .filter(|candidate| *candidate != local)
        .collect()
}

fn is_apple_product(value: &plist::Value) -> bool {
    let product = value.as_string().unwrap_or_default();
    product.starts_with("iPhone") || product.starts_with("iPad") || product.starts_with("iPod")
}

fn is_pairing_revoked(err: &IdeviceError) -> bool {
    if let IdeviceError::RemotePairing(inner) = err {
        if matches!(
            inner,
            RemotePairingError::PairVerifyFailed | RemotePairingError::PairingRejected(_)
        ) {
            return true;
        }
    }
    let text = err.to_string().to_ascii_lowercase();
    text.contains("pairverifyfailed")
        || text.contains("pair verify failed")
        || text.contains("pairingrejected")
        || text.contains("pairing rejected")
}

/// `validate_pairing` only proves the stored RPPairing key is revoked when the
/// device answers with an explicit verify/reject error. Timeouts, dropped
/// sockets, malformed frames, and unexpected responses are transient and must
/// not push the whole app into the permanent "re-pair over USB" state.
fn classify_validate_pairing(err: IdeviceError) -> DirectFailure {
    if is_pairing_revoked(&err) {
        tracing::warn!("RPPairing validate_pairing ditolak iPhone: {err}");
        DirectFailure::Rejected(format!("iPhone menolak pairing: {err}"))
    } else {
        tracing::debug!("RPPairing validate_pairing gagal sementara: {err}");
        DirectFailure::Transient(format!("validate_pairing gagal: {err}"))
    }
}

fn rejected_to_connect(failure: DirectFailure) -> ConnectError {
    match failure {
        DirectFailure::Rejected(message) => ConnectError::pairing_rejected(format!(
            "{message}. Pasangkan ulang lewat USB."
        )),
        DirectFailure::Transient(message) => ConnectError::transient(message),
    }
}

async fn tcp_connect(addr: SocketAddr) -> Result<TcpStream, String> {
    match tokio::time::timeout(TCP_CONNECT_TIMEOUT, TcpStream::connect(addr)).await {
        Ok(Ok(s)) => {
            let _ = s.set_nodelay(true);
            Ok(s)
        }
        Ok(Err(e)) => Err(format!("{addr}: {e}")),
        Err(_) => Err(format!("{addr}: koneksi timeout")),
    }
}

async fn tcp_probe(ip: IpAddr, port: u16, timeout: Duration) -> bool {
    matches!(
        tokio::time::timeout(timeout, TcpStream::connect(SocketAddr::new(ip, port))).await,
        Ok(Ok(_))
    )
}

async fn finish_adapter(mut adapter: Adapter, rsd_port: u16) -> Result<Session, DirectFailure> {
    if rsd_port == 0 {
        return Err(DirectFailure::Transient(
            "Tunnel tidak mengiklankan port RSD.".into(),
        ));
    }
    // jktcp defaults to a 1 MiB in-flight window. Over Tailscale or a slow
    // Wi-Fi hop the peer's RTT caps a 1 MiB window near 1 MB/s and the fixed
    // RTO retransmits constantly. 8 MiB keeps the pipe full at that RTT; the
    // peer's advertised window still applies.
    adapter.set_send_window(8 << 20);
    let mut handle = adapter.to_async_handle();
    let rsd_stream = tokio::time::timeout(HANDSHAKE_TIMEOUT, handle.connect(rsd_port))
        .await
        .map_err(|_| DirectFailure::Transient("Koneksi port RSD melalui tunnel timeout".into()))?
        .map_err(|e| DirectFailure::Transient(format!("Koneksi port RSD melalui tunnel gagal: {e}")))?;
    let handshake = tokio::time::timeout(HANDSHAKE_TIMEOUT, RsdHandshake::new(rsd_stream))
        .await
        .map_err(|_| DirectFailure::Transient("RSD handshake timeout".into()))?
        .map_err(|e| DirectFailure::Transient(format!("RSD handshake gagal: {e}")))?;
    Ok(Session {
        adapter: handle,
        handshake,
    })
}

fn tunnel_provider(
    ip: IpAddr,
    pairing_file: &PairingFile,
    label: &str,
) -> DirectWifiTcpProvider {
    DirectWifiTcpProvider {
        addr: ip,
        pairing_file: pairing_file.clone(),
        label: label.to_string(),
        connect_timeout: Duration::from_secs(3),
    }
}

/// RPPairing pair-verify + validate + TCP listener + TLS-PSK + CDTunnel +
/// userspace TCP stack + RSD handshake. `addr` is the address the listener
/// will be reachable on (same IP as the pairing connection).
async fn establish_rp(
    tcp: TcpStream,
    peer_ip: IpAddr,
    sending_host: &str,
    rp_bytes: &[u8],
) -> Result<Session, ConnectError> {
    let socket = RpPairingSocket::new(tcp);
    let mut rpc = RemotePairingClient::new(socket, sending_host);

    rpc.attempt_pair_verify()
        .await
        .map_err(|e| {
            if is_pairing_revoked(&e) {
                tracing::warn!("RPPairing attempt_pair_verify ditolak iPhone: {e}");
                ConnectError::pairing_rejected(format!(
                    "iPhone menolak pairing Wi-Fi ({e}). Pasangkan ulang lewat USB."
                ))
            } else {
                tracing::debug!("RPPairing attempt_pair_verify gagal: {e}");
                ConnectError::transient(format!("pair-verify gagal: {e}"))
            }
        })?;

    let mut rpf = RpPairingFile::from_bytes(rp_bytes).map_err(|e| {
        ConnectError::pairing_rejected(format!("Pairing record RPPairing di data/ tidak valid: {e}"))
    })?;
    rpc.validate_pairing(&mut rpf).await.map_err(|e| {
        rejected_to_connect(classify_validate_pairing(e))
    })?;

    let listener_port = rpc
        .create_tcp_listener()
        .await
        .map_err(|e| ConnectError::transient(format!("createListener gagal: {e}")))?;

    let tunnel_stream = {
        let target = SocketAddr::new(peer_ip, listener_port);
        match tokio::time::timeout(HANDSHAKE_TIMEOUT, TcpStream::connect(target)).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                return Err(ConnectError::transient(format!(
                    "Koneksi ke listener tunnel {target} gagal: {e}"
                )))
            }
            Err(_) => {
                return Err(ConnectError::transient(format!(
                    "Koneksi ke listener tunnel {target} timeout"
                )))
            }
        }
    };

    let tunnel = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        connect_tls_psk_tunnel_native(tunnel_stream, rpc.encryption_key()),
    )
    .await
    .map_err(|_| ConnectError::transient("Handshake TLS-PSK timeout"))?
    .map_err(|e| ConnectError::transient(format!("Handshake TLS-PSK/CDTunnel gagal: {e}")))?;

    let client_ip: IpAddr = tunnel
        .info
        .client_address
        .parse()
        .map_err(|_| ConnectError::transient(format!("Alamat tunnel klien tidak valid: {}", tunnel.info.client_address)))?;
    let server_ip: IpAddr = tunnel
        .info
        .server_address
        .parse()
        .map_err(|_| ConnectError::transient(format!("Alamat tunnel server tidak valid: {}", tunnel.info.server_address)))?;
    let mtu = tunnel.info.mtu;
    let rsd_port = tunnel.info.server_rsd_port;
    drop(rpf);

    let raw = tunnel.into_inner();
    let mut adapter = Adapter::new(Box::new(raw), client_ip, server_ip);
    adapter.set_mss((mtu as usize).min(8192).saturating_sub(60));
    finish_adapter(adapter, rsd_port).await.map_err(rejected_to_connect)
}

/// Attempt A: `com.apple.dt.remotepairingdeviced.lockdown` over plaintext
/// lockdown on TCP 62078, then pair-verify/validate, `createListener`, and a
/// TLS-PSK `CdTunnel` to the returned port. Works even when the iPhone is not
/// advertising `_remotepairing._tcp` mDNS.
async fn attempt_rp_lockdown(
    provider: &DirectWifiTcpProvider,
    ip: IpAddr,
    sending_host: &str,
    rpf: &mut RpPairingFile,
) -> Result<Session, DirectFailure> {
    let service = tokio::time::timeout(
        RP_LOCKDOWN_CONNECT_TIMEOUT,
        RemotePairingLockdownService::connect(provider),
    )
    .await
    .map_err(|_| DirectFailure::Transient("RemotePairingLockdownService timeout".into()))?
    .map_err(|e| DirectFailure::Transient(format!("RemotePairingLockdownService gagal: {e}")))?;

    let mut client = service
        .into_client(sending_host)
        .map_err(|e| DirectFailure::Transient(format!("kanal RPPairing gagal: {e}")))?;

    tokio::time::timeout(RP_REPLY_TIMEOUT, client.attempt_pair_verify())
        .await
        .map_err(|_| DirectFailure::Transient("pair-verify timeout".into()))?
        .map_err(|e| {
            if is_pairing_revoked(&e) {
                tracing::warn!("RPPairing lockdown attempt_pair_verify ditolak iPhone: {e}");
                DirectFailure::Rejected(format!("iPhone menolak pairing: {e}"))
            } else {
                tracing::debug!("RPPairing lockdown attempt_pair_verify gagal: {e}");
                DirectFailure::Transient(format!("pair-verify gagal: {e}"))
            }
        })?;

    tokio::time::timeout(RP_REPLY_TIMEOUT, client.validate_pairing(rpf))
        .await
        .map_err(|_| DirectFailure::Transient("validate_pairing timeout".into()))?
        .map_err(classify_validate_pairing)?;

    let listener_port = tokio::time::timeout(RP_REPLY_TIMEOUT, client.create_tcp_listener())
        .await
        .map_err(|_| DirectFailure::Transient("createListener timeout".into()))?
        .map_err(|e| DirectFailure::Transient(format!("createListener gagal: {e}")))?;

    let target = SocketAddr::new(ip, listener_port);
    let tunnel_tcp = match tokio::time::timeout(
        RP_REPLY_TIMEOUT,
        TcpStream::connect(target),
    )
    .await
    {
        Ok(Ok(stream)) => {
            let _ = stream.set_nodelay(true);
            stream
        }
        Ok(Err(e)) => {
            return Err(DirectFailure::Transient(format!(
                "Koneksi ke listener tunnel {target} gagal: {e}"
            )))
        }
        Err(_) => {
            return Err(DirectFailure::Transient(format!(
                "Koneksi ke listener tunnel {target} timeout"
            )))
        }
    };

    let tunnel = tokio::time::timeout(
        TLS_PSK_TIMEOUT,
        connect_tls_psk_tunnel_native(tunnel_tcp, client.encryption_key()),
    )
    .await
    .map_err(|_| DirectFailure::Transient("Handshake TLS-PSK timeout".into()))?
    .map_err(|e| DirectFailure::Transient(format!("Handshake TLS-PSK/CDTunnel gagal: {e}")))?;

    let client_ip: IpAddr = tunnel.info.client_address.parse().map_err(|_| {
        DirectFailure::Transient(format!(
            "Alamat tunnel klien tidak valid: {}",
            tunnel.info.client_address
        ))
    })?;
    let server_ip: IpAddr = tunnel.info.server_address.parse().map_err(|_| {
        DirectFailure::Transient(format!(
            "Alamat tunnel server tidak valid: {}",
            tunnel.info.server_address
        ))
    })?;
    let mtu = tunnel.info.mtu;
    let rsd_port = tunnel.info.server_rsd_port;
    let raw = tunnel.into_inner();
    let mut adapter = Adapter::new(Box::new(raw), client_ip, server_ip);
    adapter.set_mss((mtu as usize).min(8192).saturating_sub(60));
    finish_adapter(adapter, rsd_port).await
}

/// Attempt B: `com.apple.internal.devicecompute.CoreDeviceProxy` directly over
/// Wi-Fi lockdown. Requires the Apple `usbmuxd` PairRecord, which the app
/// already stores in `data/` from USB pairing.
async fn attempt_core_device_proxy(
    provider: &DirectWifiTcpProvider,
) -> Result<Session, DirectFailure> {
    let proxy = tokio::time::timeout(
        RP_LOCKDOWN_CONNECT_TIMEOUT,
        CoreDeviceProxy::connect(provider),
    )
    .await
    .map_err(|_| DirectFailure::Transient("CoreDeviceProxy timeout".into()))?
    .map_err(|e| {
        if is_pairing_revoked(&e) {
            tracing::warn!("CoreDeviceProxy ditolak iPhone: {e}");
            DirectFailure::Rejected(format!("iPhone menolak pairing: {e}"))
        } else {
            tracing::debug!("CoreDeviceProxy gagal: {e}");
            DirectFailure::Transient(format!("CoreDeviceProxy gagal: {e}"))
        }
    })?;
    let rsd_port = proxy.tunnel_info().server_rsd_port;
    let adapter = proxy
        .create_software_tunnel()
        .map_err(|e| DirectFailure::Transient(format!("Tunnel CoreDeviceProxy gagal: {e}")))?;
    finish_adapter(adapter, rsd_port).await
}

/// Confirms `ip:62078` is Apple lockdownd before spending multi-second tunnel
/// timeouts on unrelated LAN hosts. Only `GetValue ProductType` is sent; no
/// session or pairing prompt is triggered.
async fn lockdown_identity(
    ip: IpAddr,
    pairing_file: &PairingFile,
    label: &str,
) -> Result<(), String> {
    let provider = tunnel_provider(ip, pairing_file, label);
    let fut = async {
        let mut client = LockdownClient::connect(&provider)
            .await
            .map_err(|e| e.to_string())?;
        let value = client
            .get_value(Some("ProductType"), None)
            .await
            .map_err(|e| e.to_string())?;
        if is_apple_product(&value) {
            Ok(())
        } else {
            Err(format!(
                "bukan perangkat Apple (ProductType={})",
                value.as_string().unwrap_or("?")
            ))
        }
    };
    tokio::time::timeout(LOCKDOWN_PROBE_TIMEOUT, fut)
        .await
        .map_err(|_| "tidak menjawab sebagai lockdownd Apple".to_string())?
}

async fn connect_lockdown(
    ip: IpAddr,
    pairing_file: &PairingFile,
    label: &str,
    rp_bytes: &[u8],
) -> Result<Session, ConnectError> {
    let provider = tunnel_provider(ip, pairing_file, label);
    let mut rpf = RpPairingFile::from_bytes(rp_bytes).map_err(|e| {
        ConnectError::pairing_rejected(format!("Pairing record RPPairing di data/ tidak valid: {e}"))
    })?;
    match attempt_rp_lockdown(&provider, ip, label, &mut rpf).await {
        Ok(session) => Ok(session),
        Err(DirectFailure::Rejected(message)) => Err(ConnectError::pairing_rejected(format!(
            "{message}. Pasangkan ulang lewat USB."
        ))),
        Err(DirectFailure::Transient(first)) => {
            match attempt_core_device_proxy(&provider).await {
                Ok(session) => Ok(session),
                Err(DirectFailure::Rejected(message)) => Err(ConnectError::pairing_rejected(
                    format!("{message}. Pasangkan ulang lewat USB."),
                )),
                Err(DirectFailure::Transient(second)) => {
                    Err(ConnectError::transient(format!("{first}; {second}")))
                }
            }
        }
    }
}

/// Tries one host with zero multicast dependency: lockdownd reachability,
/// unicast mDNS for the live Remote Pairing port, RPPairing, then direct
/// lockdown attempts A/B.
async fn try_direct_wifi_host(
    ip: IpAddr,
    pairing_file: &Option<PairingFile>,
    sending_host: &str,
    rp_bytes: &[u8],
) -> Result<(Session, IpAddr), ConnectError> {
    if !tcp_probe(ip, LOCKDOWN_PORT, HOST_PROBE_TIMEOUT).await {
        return Err(ConnectError::transient(format!(
            "port {LOCKDOWN_PORT} tidak terbuka"
        )));
    }
    let mut errors: Vec<String> = Vec::new();
    if let Some(port) = query_unicast_rp_port(ip, UNICAST_QUERY_TIMEOUT).await {
        tracing::info!("Wi-Fi lokal: unicast mDNS {ip} -> Remote Pairing port {port}");
        match tcp_connect(SocketAddr::new(ip, port)).await {
            Ok(tcp) => match establish_rp(tcp, ip, sending_host, rp_bytes).await {
                Ok(session) => {
                    tracing::info!("Wi-Fi lokal: tunnel Remote Pairing tersambung ke {ip}:{port}");
                    return Ok((session, ip));
                }
                Err(e) => {
                    if e.kind == ConnectFailure::PairingRejected {
                        return Err(e);
                    }
                    errors.push(format!("RP {ip}:{port}: {}", e.message));
                }
            },
            Err(e) => errors.push(e),
        }
    }
    let Some(pairing_file) = pairing_file else {
        errors.push("pair record USB tidak tersedia untuk lockdown Wi-Fi".into());
        return Err(ConnectError::transient(errors.join(" | ")));
    };
    if let Err(e) = lockdown_identity(ip, pairing_file, sending_host).await {
        errors.push(format!("lockdown {ip}: {e}"));
        return Err(ConnectError::transient(errors.join(" | ")));
    }
    match connect_lockdown(ip, pairing_file, sending_host, rp_bytes).await {
        Ok(session) => {
            tracing::info!("Wi-Fi lokal: tunnel lockdown/CoreDeviceProxy tersambung ke {ip}");
            return Ok((session, ip));
        }
        Err(e) => {
            if e.kind == ConnectFailure::PairingRejected {
                return Err(e);
            }
            errors.push(format!("lockdown {ip}: {}", e.message));
        }
    }
    Err(ConnectError::transient(errors.join(" | ")))
}

async fn scan_lockdown_hosts(hosts: Vec<Ipv4Addr>, timeout: Duration) -> Vec<IpAddr> {
    let semaphore = Arc::new(Semaphore::new(SCAN_CONCURRENCY));
    let mut tasks = JoinSet::new();
    for host in hosts {
        let sem = semaphore.clone();
        tasks.spawn(async move {
            let Ok(_permit) = sem.acquire_owned().await else {
                return None;
            };
            let ip = IpAddr::V4(host);
            if tcp_probe(ip, LOCKDOWN_PORT, timeout).await {
                Some(ip)
            } else {
                None
            }
        });
    }
    let mut found = Vec::new();
    while let Some(result) = tasks.join_next().await {
        if let Ok(Some(ip)) = result {
            found.push(ip);
        }
    }
    found.sort_by_key(|ip| match ip {
        IpAddr::V4(v4) => u32::from(*v4),
        IpAddr::V6(_) => 0,
    });
    found
}

/// Local Wi-Fi connection with three discovery layers:
/// 1. cached IP from the last successful connection (unicast mDNS + lockdown),
/// 2. multicast mDNS browse and an ARP/TCP scan of the local /24 in parallel,
/// 3. per-host unicast mDNS -> RPPairing, then lockdown attempt A/B.
///
/// Returns the live tunnel and the iPhone IP so callers can cache it.
pub async fn connect_wifi(
    sending_host: &str,
    rp_bytes: &[u8],
    pair_record_bytes: &[u8],
    cached_ip: Option<IpAddr>,
) -> Result<(Session, IpAddr), ConnectError> {
    // Validate the RPPairing record before dialing. The identifier inside is
    // a UUID derived at pairing time and is not the host name the phone knows;
    // the human host name is passed in from the single engine-level source.
    RpPairingFile::from_bytes(rp_bytes).map_err(|e| {
        ConnectError::pairing_rejected(format!("Pairing record RPPairing di data/ tidak valid: {e}"))
    })?;
    let pairing_file = PairingFile::from_bytes(pair_record_bytes).ok();
    let mut errors: Vec<String> = Vec::new();
    let mut saw_rejected = false;

    if let Some(ip) = cached_ip.filter(|ip| ip.is_ipv4()) {
        match try_direct_wifi_host(ip, &pairing_file, sending_host, rp_bytes).await {
            Ok(found) => return Ok(found),
            Err(e) => {
                if e.kind == ConnectFailure::PairingRejected {
                    return Err(e);
                }
                tracing::debug!("Wi-Fi lokal: cache {ip} gagal: {}", e.message);
                errors.push(format!("cache {ip}: {}", e.message));
            }
        }
    }

    let browse = async {
        match tokio::time::timeout(
            Duration::from_secs(4),
            tokio::task::spawn_blocking(|| browse_blocking(MDNS_BROWSE_TIMEOUT)),
        )
        .await
        {
            Ok(Ok(Ok(services))) => services,
            Ok(Ok(Err(e))) => {
                tracing::debug!("mDNS multicast gagal: {e}");
                Vec::new()
            }
            _ => Vec::new(),
        }
    };
    let scan = async {
        let Some(local) = local_ipv4() else {
            return Vec::new();
        };
        if !local.is_private() {
            tracing::debug!("Wi-Fi lokal: IP default {local} bukan LAN privat; scan /24 dilewati");
            return Vec::new();
        }
        tracing::debug!("Wi-Fi lokal: scan port {LOCKDOWN_PORT} di {local}/24");
        scan_lockdown_hosts(scan_hosts(local), SCAN_PROBE_TIMEOUT).await
    };
    let (services, scanned) = tokio::join!(browse, scan);

    for svc in &services {
        let mut targets: Vec<SocketAddr> = Vec::new();
        if let Ok(Ok(addrs)) = tokio::time::timeout(
            Duration::from_secs(1),
            tokio::net::lookup_host((svc.host.as_str(), svc.port)),
        )
        .await
        {
            targets.extend(addrs);
        }
        targets.extend(svc.addrs.iter().copied());
        let mut seen: HashSet<SocketAddr> = HashSet::new();
        for target in targets {
            if !seen.insert(target) {
                continue;
            }
            match tcp_connect(target).await {
                Ok(tcp) => match establish_rp(tcp, target.ip(), sending_host, rp_bytes).await {
                    Ok(session) => {
                        tracing::info!("Wi-Fi lokal: mDNS multicast -> {} ({target})", svc.host);
                        return Ok((session, target.ip()));
                    }
                    Err(e) => {
                        if e.kind == ConnectFailure::PairingRejected {
                            saw_rejected = true;
                        }
                        errors.push(format!("[{}] {}", svc.host, e.message));
                    }
                },
                Err(e) => errors.push(e),
            }
        }
    }

    if !scanned.is_empty() {
        tracing::info!(
            "Wi-Fi lokal: {} kandidat port {LOCKDOWN_PORT} di LAN ({})",
            scanned.len(),
            scanned
                .iter()
                .map(|ip| ip.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    for ip in scanned {
        if Some(ip) == cached_ip {
            continue;
        }
        match try_direct_wifi_host(ip, &pairing_file, sending_host, rp_bytes).await {
            Ok(found) => return Ok(found),
            Err(e) => {
                if e.kind == ConnectFailure::PairingRejected {
                    return Err(e);
                }
                errors.push(format!("{ip}: {}", e.message));
            }
        }
    }

    let message = if errors.is_empty() {
        "Tidak ada iPhone di Wi-Fi lokal (_remotepairing._tcp tidak ditemukan lewat mDNS multicast, unicast, maupun scan LAN). Pastikan iPhone satu jaringan dengan PC ini dan Wi-Fi sync aktif, atau sambungkan sekali lewat USB.".to_string()
    } else {
        let detail: Vec<String> = errors.into_iter().take(8).collect();
        format!("Gagal terhubung ke iPhone lewat Wi-Fi lokal. {}", detail.join(" | "))
    };
    Err(if saw_rejected {
        ConnectError::pairing_rejected(message)
    } else {
        ConnectError::transient(message)
    })
}

/// Tailscale direct-IP connection. mDNS does not cross Tailscale, so this
/// dials the chosen peer's Tailscale IP on the standard remote pairing port.
pub async fn connect_tailscale(
    ip: IpAddr,
    port: u16,
    sending_host: &str,
    rp_bytes: &[u8],
) -> Result<Session, ConnectError> {
    let target = SocketAddr::new(ip, if port == 0 { REMOTE_PAIRING_PORT } else { port });
    let tcp = tcp_connect(target).await.map_err(|e| {
        ConnectError::transient(format!("Tidak bisa menghubungi iPhone lewat Tailscale ({target}): {e}"))
    })?;
    establish_rp(tcp, ip, sending_host, rp_bytes).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_bytes(hex: &str) -> Vec<u8> {
        let compact: String = hex.chars().filter(|c| !c.is_whitespace()).collect();
        (0..compact.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&compact[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn ptr_query_matches_rfc6762_unicast_remotepairing_bytes() {
        let expected: [u8; 43] = [
            0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 14, b'_',
            b'r', b'e', b'm', b'o', b't', b'e', b'p', b'a', b'i', b'r', b'i', b'n', b'g', 4,
            b'_', b't', b'c', b'p', 5, b'l', b'o', b'c', b'a', b'l', 0, 0x00, 0x0C, 0x80, 0x01,
        ];
        assert_eq!(build_ptr_query(SERVICE_TYPE), expected);
    }

    #[test]
    fn parses_srv_port_from_real_ios_unicast_response() {
        // Captured from iPhone15,5 (Widew, iOS 27) answering a QU PTR query
        // on 192.168.1.7:5353; PTR, SRV, TXT and A/AAAA records with
        // compression pointers.
        let packet = hex_bytes(
            "0000840000010001000000050e5f72656d6f746570616972696e67045f746370056c6f63616c00\
             000c8001c00c000c00010000000a00272430463239374536392d383444312d343536422d394545\
             332d313945344133463634394246c00cc037002100010000000a001000000000c0000757696465\
             772d32c020c037001000010000000a00592f6964656e7469666965723d30463239374536392d\
             383444312d343536422d394545332d31394534413346363439424610617574685461673d594c\
             72546272494b067665723d3236086d696e5665723d3807666c6167733d30c070001c00010000\
             000a0010fe800000000000000c75553cff8a0f58c070000100010000000a0004c0a80107c070\
             001c00010000000a0010240400c0ba01f9641441898e86c2038b",
        );
        assert_eq!(parse_mdns_srv_port(&packet), Some(49152));
    }

    #[test]
    fn rejects_truncated_or_wrong_type_dns_packets() {
        assert_eq!(parse_mdns_srv_port(&[]), None);
        assert_eq!(parse_mdns_srv_port(&[0u8; 11]), None);
        assert_eq!(parse_mdns_srv_port(&[0u8; 12]), None);
        let mut a_only = vec![0u8; 12];
        a_only[6] = 1; // ANCOUNT = 1
        a_only.extend_from_slice(&[0xC0, 0x0C, 0x00, 0x01, 0x00, 0x01]); // name ptr, TYPE A
        a_only.extend_from_slice(&[0, 0, 0, 10, 0, 4, 192, 168, 1, 7]);
        assert_eq!(parse_mdns_srv_port(&a_only), None);
        // SRV record whose RDATA length runs past the packet.
        let mut truncated = vec![0u8; 12];
        truncated[6] = 1;
        truncated.extend_from_slice(&[0xC0, 0x0C, 0x00, 0x21, 0x00, 0x01]);
        truncated.extend_from_slice(&[0, 0, 0, 10, 0, 16, 0, 0, 0, 0, 0xC0, 0x00]);
        assert_eq!(parse_mdns_srv_port(&truncated), None);
    }

    #[test]
    fn scan_hosts_covers_slash24_without_self() {
        let local = Ipv4Addr::new(192, 168, 1, 14);
        let hosts = scan_hosts(local);
        assert_eq!(hosts.len(), 253);
        assert!(!hosts.contains(&local));
        assert!(hosts.contains(&Ipv4Addr::new(192, 168, 1, 1)));
        assert!(hosts.contains(&Ipv4Addr::new(192, 168, 1, 7)));
        assert!(hosts.contains(&Ipv4Addr::new(192, 168, 1, 254)));
        let other = scan_hosts(Ipv4Addr::new(10, 0, 5, 200));
        assert_eq!(other.len(), 253);
        assert!(other.contains(&Ipv4Addr::new(10, 0, 5, 1)));
        assert!(!other.contains(&Ipv4Addr::new(10, 0, 5, 200)));
    }

    #[test]
    fn apple_product_filter_accepts_iphone_and_ipad_only() {
        assert!(is_apple_product(&plist::Value::String("iPhone15,5".into())));
        assert!(is_apple_product(&plist::Value::String("iPad14,3".into())));
        assert!(!is_apple_product(&plist::Value::String("Mac14,2".into())));
        assert!(!is_apple_product(&plist::Value::Boolean(true)));
    }

    #[test]
    fn validate_pairing_only_marks_explicit_rejections_permanent() {
        let rejected = [
            IdeviceError::RemotePairing(RemotePairingError::PairVerifyFailed),
            IdeviceError::RemotePairing(RemotePairingError::PairingRejected(
                "host not paired".into(),
            )),
        ];
        for err in rejected {
            assert!(
                matches!(classify_validate_pairing(err), DirectFailure::Rejected(_)),
                "explicit device rejection must be permanent"
            );
        }

        let transient = [
            IdeviceError::Timeout,
            IdeviceError::Socket(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "peer closed",
            )),
            IdeviceError::UnexpectedResponse("failed to deserialize".into()),
            IdeviceError::RemotePairing(RemotePairingError::MalformedTlv),
            IdeviceError::RemotePairing(RemotePairingError::UnknownTlv(7)),
            IdeviceError::RemotePairing(RemotePairingError::ChachaEncryption(
                chacha20poly1305::Error,
            )),
        ];
        for err in transient {
            assert!(
                matches!(classify_validate_pairing(err), DirectFailure::Transient(_)),
                "transport/protocol errors must remain retryable"
            );
        }
    }

    #[test]
    fn rejected_connect_error_is_permanent_and_transient_is_not() {
        let rejected = rejected_to_connect(DirectFailure::Rejected("denied".into()));
        assert_eq!(rejected.kind, ConnectFailure::PairingRejected);
        let transient = rejected_to_connect(DirectFailure::Transient("timeout".into()));
        assert_eq!(transient.kind, ConnectFailure::Transient);
    }
}
