use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr, SocketAddrV6};
use std::time::{Duration, Instant};

use idevice::remote_pairing::{
    connect_tls_psk_tunnel_native, RemotePairingClient, RpPairingFile, RpPairingSocket,
};
use idevice::rsd::RsdHandshake;
use idevice::tcp::adapter::Adapter;
use mdns_sd::{ScopedIp, ServiceDaemon, ServiceEvent};
use tokio::net::TcpStream;

use super::{ConnectError, Session};

pub const SERVICE_TYPE: &str = "_remotepairing._tcp.local.";
pub const REMOTE_PAIRING_PORT: u16 = 49152;
const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(12);

#[derive(Debug, Clone)]
pub struct Discovered {
    pub host: String,
    pub port: u16,
    pub addrs: Vec<SocketAddr>,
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
            Err(_) => {
                // Timeout slice elapsed; loop checks the overall deadline.
            }
        }
    }
    let _ = daemon.stop_browse(SERVICE_TYPE);
    let _ = daemon.shutdown();
    Ok(out)
}

async fn tcp_connect(addr: SocketAddr) -> Result<TcpStream, String> {
    match tokio::time::timeout(TCP_CONNECT_TIMEOUT, TcpStream::connect(addr)).await {
        Ok(Ok(s)) => Ok(s),
        Ok(Err(e)) => Err(format!("{addr}: {e}")),
        Err(_) => Err(format!("{addr}: koneksi timeout")),
    }
}

/// RPPairing pair-verify + validate + TCP listener + TLS-PSK + CDTunnel +
/// userspace TCP stack + RSD handshake. `addr` is the address the listener
/// will be reachable on (same IP as the pairing connection).
async fn establish_rp(
    tcp: TcpStream,
    peer_ip: IpAddr,
    host_id: &str,
    rp_bytes: &[u8],
) -> Result<Session, ConnectError> {
    let socket = RpPairingSocket::new(tcp);
    let mut rpc = RemotePairingClient::new(socket, host_id);

    rpc.attempt_pair_verify()
        .await
        .map_err(|e| ConnectError::transient(format!("pair-verify gagal: {e}")))?;

    let mut rpf = RpPairingFile::from_bytes(rp_bytes)
        .map_err(|e| ConnectError::pairing_rejected(format!("Pairing record RPPairing di data/ tidak valid: {e}")))?;
    rpc.validate_pairing(&mut rpf).await.map_err(|_| {
        ConnectError::pairing_rejected(
            "iPhone tidak mengenali PC ini sebagai perangkat yang dipasangkan. Pasangkan ulang lewat USB.",
        )
    })?;

    let listener_port = rpc
        .create_tcp_listener()
        .await
        .map_err(|e| ConnectError::transient(format!("createListener gagal: {e}")))?;

    let tunnel_stream = {
        let target = SocketAddr::new(peer_ip, listener_port);
        match tokio::time::timeout(HANDSHAKE_TIMEOUT, TcpStream::connect(target)).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => return Err(ConnectError::transient(format!("Koneksi ke listener tunnel {target} gagal: {e}"))),
            Err(_) => return Err(ConnectError::transient(format!("Koneksi ke listener tunnel {target} timeout"))),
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
    if rsd_port == 0 {
        return Err(ConnectError::transient("Tunnel tidak mengiklankan port RSD."));
    }
    drop(rpf);

    let raw = tunnel.into_inner();
    let mut adapter = Adapter::new(Box::new(raw), client_ip, server_ip);
    let mss = (mtu as usize).min(8192).saturating_sub(60);
    adapter.set_mss(mss);
    // jktcp defaults to a 1 MiB in-flight window. Over Tailscale a Wi-Fi-saved
    // iPhone answers with ~1 s RTT, so 1 MiB caps a transfer near 1 MB/s and
    // the fixed 200 ms RTO retransmits constantly. 8 MiB keeps the pipe full
    // at that RTT; the peer's advertised window still applies.
    adapter.set_send_window(8 << 20);
    let mut handle = adapter.to_async_handle();
    let rsd_stream = tokio::time::timeout(HANDSHAKE_TIMEOUT, handle.connect(rsd_port))
        .await
        .map_err(|_| ConnectError::transient("Koneksi port RSD melalui tunnel timeout"))?
        .map_err(|e| ConnectError::transient(format!("Koneksi port RSD melalui tunnel gagal: {e}")))?;
    let handshake = tokio::time::timeout(HANDSHAKE_TIMEOUT, RsdHandshake::new(rsd_stream))
        .await
        .map_err(|_| ConnectError::transient("RSD handshake timeout"))?
        .map_err(|e| ConnectError::transient(format!("RSD handshake gagal: {e}")))?;
    Ok(Session {
        adapter: handle,
        handshake,
    })
}

/// Discovers the paired iPhone on the local network using mDNS, then
/// establishes the RPPairing tunnel. DNS lookup of the advertised hostname is
/// tried first, then every resolved IP.
pub async fn connect_wifi(host_id: &str, rp_bytes: &[u8]) -> Result<Session, ConnectError> {
    let owner = host_id.to_string();
    let services = tokio::time::timeout(
        Duration::from_secs(8),
        tokio::task::spawn_blocking(move || browse_blocking(Duration::from_secs(5))),
    )
    .await
    .map_err(|_| ConnectError::transient("Pencarian mDNS timeout"))?
    .map_err(|e| ConnectError::transient(format!("Pencarian mDNS gagal: {e}")))?
    .map_err(|e| ConnectError::transient(format!("Pencarian mDNS gagal: {e}")))?;

    if services.is_empty() {
        return Err(ConnectError::transient(
            "Tidak ada iPhone di Wi-Fi lokal (_remotepairing._tcp tidak ditemukan). Pastikan iPhone satu jaringan dengan PC ini.",
        ));
    }

    let mut errors: Vec<String> = Vec::new();
    let mut saw_rejected = false;
    for svc in &services {
        let mut targets: Vec<SocketAddr> = Vec::new();
        if let Ok(addrs) = tokio::net::lookup_host((svc.host.as_str(), svc.port)).await {
            targets.extend(addrs);
        }
        targets.extend(svc.addrs.iter().copied());
        let mut seen: HashSet<SocketAddr> = HashSet::new();
        for target in targets {
            if !seen.insert(target) {
                continue;
            }
            match tcp_connect(target).await {
                Ok(tcp) => {
                    match establish_rp(tcp, target.ip(), &owner, rp_bytes).await {
                        Ok(session) => return Ok(session),
                        Err(e) => {
                            if e.kind == super::ConnectFailure::PairingRejected {
                                saw_rejected = true;
                            }
                            errors.push(format!("[{}] {}", svc.host, e.message));
                        }
                    }
                }
                Err(e) => errors.push(e),
            }
        }
    }
    let message = format!(
        "Gagal terhubung ke iPhone lewat Wi-Fi lokal. {}",
        errors.join(" | ")
    );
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
    host_id: &str,
    rp_bytes: &[u8],
) -> Result<Session, ConnectError> {
    let target = SocketAddr::new(ip, if port == 0 { REMOTE_PAIRING_PORT } else { port });
    let tcp = tcp_connect(target).await.map_err(|e| {
        ConnectError::transient(format!("Tidak bisa menghubungi iPhone lewat Tailscale ({target}): {e}"))
    })?;
    establish_rp(tcp, ip, host_id, rp_bytes).await
}
