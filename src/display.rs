//! Screen media actor: CoreDevice displayservice bring-up, RTP/HEVC receive,
//! RTCP/RCTL feedback, rotation polling and stall watchdog.
//!
//! Protocol references:
//! - Bring-up order, offers and parameters: idevice
//!   `tools/src/coredevice_stream.rs`.
//! - streamConfig / SSRC naming, RTP receive, RCTL, RR loops, stall detection:
//!   pymobiledevice3 `remote/core_device/screen_stream.py`, `rtp.py`.
//! - Rotation and frame orientation: pymobiledevice3 `serve_web/viewer.js`.

use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use flate2::write::ZlibEncoder;
use flate2::Compression;
use idevice::core_device::{
    build_frame_ack, build_keyframe_request, build_liveness, build_screen_audio_offer,
    build_start_audio_parameters, build_start_video_parameters, is_rtcp, CallInfoBlob,
    DisplayServiceClient, ReportBlock, RtpPacket,
};
use idevice::tcp::handle::UdpSocketHandle;
use idevice::ReadWrite;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::audio::{AudioDecoder, AudioGate};
use crate::device::Session;
use crate::hevc::{self, HevcDepacketizer};
use crate::input;
use crate::swdecode::SoftwareDecoder;
use crate::video::VideoBus;

pub const DISPLAY_SERVICE: &str = "com.apple.coredevice.displayservice";

/// What the controller advertises as its own supported features. Device Hub
/// sends 140; echoing the device's larger mask breaks video negotiation.
const CLIENT_SUPPORTED_FEATURES: u64 = 140;
const AUDIO_SENDER_PORT: u16 = 50000;
const VIDEO_SENDER_PORT: u16 = 50001;
const AUDIO_FALLBACK_RTCP_PORT: u16 = 50000;
const VIDEO_FALLBACK_RTCP_PORT: u16 = 50001;
const RTP_HEADER_LEN: usize = 12;

/// No datagram (RTP or RTCP sender report) for this long = stalled stream.
pub const STALL_SECS: f64 = 5.0;
const RCTL_INTERVAL: Duration = Duration::from_millis(25);
const RTCP_INTERVAL: Duration = Duration::from_secs(1);
const ROTATION_INTERVAL: Duration = Duration::from_secs(2);
const WATCHDOG_INTERVAL: Duration = Duration::from_millis(500);
const IDR_MIN_INTERVAL: Duration = Duration::from_millis(700);
/// While desynchronised the receiver keeps re-asking for an IDR at
/// `IDR_MIN_INTERVAL`. If no decodable keyframe arrives within this window,
/// stop the receive loop so the watchdog restarts the media stream.
const RESYNC_TIMEOUT: Duration = Duration::from_secs(10);
const STOP_MEDIA_TIMEOUT: Duration = Duration::from_secs(2);
const TASK_JOIN_TIMEOUT: Duration = Duration::from_secs(1);

/// SSRC for an empty CNAME matches Xcode's SDES chunks.
const CNAME: &str = "";

const NEGOTIATOR_MODE_COREDEVICE_SCREEN: i64 = 5;
/// HEVC feature string from idevice's `build_screen_video_offer`.
const SCREEN_HEVC_FLS: &str =
    "FLS;MS:-1;LF:-1;LTR;CABAC;POS:0;EOD:1;HTS:2;RR:3;AR:16/9,5/8;XR:16/9,5/8;";

/// Minimal protobuf wire-format writer for the AVConference negotiation blob.
struct Proto(Vec<u8>);

impl Proto {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn varint(&mut self, mut v: u64) {
        loop {
            let mut byte = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                byte |= 0x80;
            }
            self.0.push(byte);
            if v == 0 {
                break;
            }
        }
    }

    fn uint(&mut self, field: u32, v: u64) {
        self.varint(u64::from(field << 3));
        self.varint(v);
    }

    fn bytes(&mut self, field: u32, v: &[u8]) {
        self.varint(u64::from((field << 3) | 2));
        self.varint(v.len() as u64);
        self.0.extend_from_slice(v);
    }

    fn string(&mut self, field: u32, v: &str) {
        self.bytes(field, v.as_bytes());
    }

    fn message(&mut self, field: u32, f: impl FnOnce(&mut Proto)) {
        let mut sub = Proto::new();
        f(&mut sub);
        self.bytes(field, &sub.0);
    }
}

fn ntp_now() -> u64 {
    const UNIX_TO_NTP: u64 = 2_208_988_800;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs() + UNIX_TO_NTP;
    let frac = ((now.subsec_nanos() as u64) << 32) / 1_000_000_000;
    (secs << 32) | frac
}

/// Builds the `negotiatorOffer` for the device screen video stream.
///
/// Mirrors `idevice::core_device::build_screen_video_offer` except that
/// VideoSettings field 2 (`allowRTCPFB`) is 1. Without it the device ignores
/// FIR keyframe requests (`MOTION_TEAR_FINDINGS.md`), so a dropped delta would
/// leave the picture frozen until a natural IDR.
fn build_video_offer(
    call_id: &str,
    call_info: &CallInfoBlob,
    ssrc: u32,
) -> Result<Vec<u8>, String> {
    fn format_desc(e: &mut Proto, variant: u64) {
        e.message(2, |m| {
            m.uint(1, 1);
            m.uint(2, variant);
            m.uint(3, 0xc3c3);
            m.uint(4, 0);
        });
    }

    let mut e = Proto::new();
    e.uint(1, 1);
    e.uint(2, 1);
    e.message(5, |m| {
        m.uint(1, u64::from(ssrc));
        m.uint(2, 1); // allowRTCPFB
        m.message(3, |c| {
            c.uint(1, 123);
            format_desc(c, 1);
            format_desc(c, 2);
            format_desc(c, 1);
            format_desc(c, 2);
            c.string(3, "FLS;SW:1;");
            c.uint(4, 1);
        });
        m.message(3, |c| {
            c.uint(1, 100);
            format_desc(c, 1);
            format_desc(c, 2);
            c.string(3, SCREEN_HEVC_FLS);
            c.uint(4, 14);
        });
        m.uint(7, 1);
        m.uint(8, 63);
        m.uint(12, 1);
    });

    fn param(e: &mut Proto, id: u64, value: u64, flags: Option<u64>) {
        e.message(9, |m| {
            m.uint(1, id);
            m.uint(2, value);
            if let Some(f) = flags {
                m.uint(3, f);
            }
        });
    }

    e.string(6, "Viceroy 1.7.0");
    e.uint(8, 0);
    param(&mut e, 0, 20_000_000, Some(0x18000));
    param(&mut e, 4074, 0, Some(0x4000));
    param(&mut e, 0, 60_000_000, Some(0x40000));
    param(&mut e, 0, 40_000_000, Some(0x3000));
    param(&mut e, 16, 4100, None);
    param(&mut e, 0, 6_000_000, Some(0x20000));
    param(&mut e, 4, 6500, None);
    param(&mut e, 0, 100_000_000, Some(0x100000));
    param(&mut e, 1, 299, None);
    param(&mut e, 0, 75_000_000, Some(0x80000));
    e.uint(13, ntp_now());
    e.uint(14, 2);
    e.uint(16, 0);
    e.uint(18, 1);

    let mut z = ZlibEncoder::new(Vec::new(), Compression::default());
    z.write_all(&e.0)
        .map_err(|err| format!("zlib compress video offer: {err}"))?;
    let blob = z
        .finish()
        .map_err(|err| format!("zlib finish video offer: {err}"))?;

    let mut dict = plist::Dictionary::new();
    dict.insert(
        "avcMediaStreamOptionCallID".into(),
        plist::Value::String(call_id.into()),
    );
    dict.insert(
        "avcMediaStreamNegotiatorMediaBlob".into(),
        plist::Value::Data(blob),
    );
    dict.insert(
        "avcMediaStreamNegotiatorMode".into(),
        plist::Value::Integer(NEGOTIATOR_MODE_COREDEVICE_SCREEN.into()),
    );
    dict.insert(
        "avcMediaStreamOptionRemoteEndpointInfo".into(),
        plist::Value::Data(call_info.encode()),
    );
    let mut out = Vec::new();
    plist::to_writer_binary(&mut out, &plist::Value::Dictionary(dict))
        .map_err(|err| format!("encode video offer: {err}"))?;
    Ok(out)
}

/// Asynchronous signals from the media actor. Normal stop is observed through
/// `MediaHandle::stop`; this channel only carries failures that need the
/// supervisor to tear the session down and reconnect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaEvent {
    /// The device stopped sending datagrams for `STALL_SECS`. Tagged with
    /// the session generation so a watchdog from a torn-down session cannot
    /// tear down the next one.
    Stalled { generation: u64 },
}

/// Negotiated per-stream fields from the device's `streamConfig` answer.
/// Names follow the device's perspective: `LocalSSRC` is the device's own
/// SSRC, `RemoteSSRC` is ours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamConfig {
    pub rtcp_port: u16,
    pub our_ssrc: u32,
    pub device_ssrc: u32,
}

fn plist_u64(v: &plist::Value) -> Option<u64> {
    v.as_unsigned_integer()
        .or_else(|| v.as_signed_integer().and_then(|n| u64::try_from(n).ok()))
        .or_else(|| v.as_string().and_then(|s| s.trim().parse().ok()))
}

/// Reads `answer["connection"]["streamConfig"]`.
pub fn parse_stream_config(
    answer: &plist::Value,
    fallback_rtcp_port: u16,
    fallback_our_ssrc: u32,
) -> StreamConfig {
    let cfg = answer
        .as_dictionary()
        .and_then(|d| d.get("connection"))
        .and_then(|c| c.as_dictionary())
        .and_then(|c| c.get("streamConfig"))
        .and_then(|s| s.as_dictionary());
    let get = |key: &str| cfg.and_then(|d| d.get(key)).and_then(plist_u64);
    StreamConfig {
        rtcp_port: get("SourcePort")
            .map(|p| p as u16)
            .filter(|p| *p != 0)
            .unwrap_or(fallback_rtcp_port),
        our_ssrc: get("RemoteSSRC")
            .map(|s| s as u32)
            .filter(|s| *s != 0)
            .unwrap_or(fallback_our_ssrc),
        device_ssrc: get("LocalSSRC").map(|s| s as u32).unwrap_or(0),
    }
}

/// Extended highest sequence number (RFC 3550, `cycles << 16 | seq`).
/// A late packet never moves the counter backwards.
pub fn extend_sequence(highest: u32, seq: u16) -> u32 {
    let mut cycles = (highest >> 16) & 0xFFFF;
    if seq < (highest & 0xFFFF) as u16 && ((highest & 0xFFFF) as u16 - seq) > 0x8000 {
        cycles = (cycles + 1) & 0xFFFF;
    }
    let extended = (cycles << 16) | seq as u32;
    if highest == 0 || extended.wrapping_sub(highest) < 0x8000_0000 {
        extended
    } else {
        highest
    }
}

/// AVConference `RCTL` receiver feedback (RTCP APP, PT 204, 32 bytes).
/// Byte layout decoded from Xcode's mirror (`_build_rctl_packet`):
/// `80 cc 0007 ssrc "RCTL" 85000004 w2 w3 w4 w5` with
/// - w2 = received RTP timestamp >> 8 in the high 16 bits
/// - w3 = packet count of the last frame
/// - w4 = (RTP timestamp / 24) in the high 16 bits (arrival on the 24 kHz base)
/// - w5 = packets received (low 16 bits) in the high half | 0xEA61 constant
pub fn build_rctl_packet(
    our_ssrc: u32,
    rtp_last_ts: u32,
    last_frame_pkts: u16,
    packets_received: u32,
) -> [u8; 32] {
    let mut out = [0u8; 32];
    out[0] = 0x80;
    out[1] = 0xCC;
    out[2..4].copy_from_slice(&7u16.to_be_bytes());
    out[4..8].copy_from_slice(&our_ssrc.to_be_bytes());
    out[8..12].copy_from_slice(b"RCTL");
    out[12..16].copy_from_slice(&0x8500_0004u32.to_be_bytes());
    let w2 = ((rtp_last_ts >> 8) & 0xFFFF) << 16;
    let w3 = u32::from(last_frame_pkts);
    let w4 = ((rtp_last_ts / 24) & 0xFFFF) << 16;
    let w5 = ((packets_received & 0xFFFF) << 16) | 0xEA61;
    out[16..20].copy_from_slice(&w2.to_be_bytes());
    out[20..24].copy_from_slice(&w3.to_be_bytes());
    out[24..28].copy_from_slice(&w4.to_be_bytes());
    out[28..32].copy_from_slice(&w5.to_be_bytes());
    out
}

#[derive(Default)]
struct VideoShared {
    packets_received: u32,
    last_ts: u32,
    last_frame_pkts: u16,
    highest_seq: u32,
    our_ssrc: u32,
    device_ssrc: u32,
    last_datagram: Option<Instant>,
}

#[derive(Default)]
struct AudioShared {
    packets_received: u32,
    highest_seq: u32,
}

/// A running screen stream. Dropping it without calling `stop` leaves the
/// device-side session to the daemon's duplicate-stream cleanup; always stop
/// through `MediaHandle::stop` so the device session is released promptly.
pub struct MediaHandle {
    stop_tx: watch::Sender<bool>,
    tasks: Vec<JoinHandle<()>>,
    client: DisplayServiceClient<Box<dyn ReadWrite>>,
    video: VideoBus,
    stream: u64,
    decoder_alive: Arc<AtomicBool>,
    audio: Arc<AudioGate>,
}

/// Brings up audio then video on one shared session id, binds the two UDP
/// receivers on the tunnel adapter and starts the receive/feedback tasks.
/// Decoded frames are published in-process through [`VideoBus`].
pub async fn start(
    session: &Session,
    video: VideoBus,
    rotation: Arc<AtomicI32>,
    events: UnboundedSender<MediaEvent>,
    generation: u64,
) -> Result<MediaHandle, String> {
    let display_info = input::query_display_info(session).await?;
    rotation.store(display_info.rotation, Ordering::Relaxed);

    // Calling `session.service::<T>()` directly inside the engine future hits
    // a rustc HRTB limitation for `RsdService`; open the advertised port
    // explicitly, exactly as the clipboard and HID paths do.
    let port = session
        .service_port(DISPLAY_SERVICE)
        .ok_or_else(|| format!("Layanan {DISPLAY_SERVICE} tidak diiklankan iPhone."))?;
    let adapter = session.adapter.clone();
    let mut adapter_conn = adapter.clone();
    let stream = adapter_conn
        .connect(port)
        .await
        .map_err(|e| format!("Layanan display tidak dapat dihubungi: {e}"))?;
    let boxed: Box<dyn ReadWrite> = Box::new(stream);
    let mut client = <DisplayServiceClient<Box<dyn ReadWrite>> as idevice::RsdService>::from_stream(
        boxed,
    )
    .await
    .map_err(|e| format!("Handshake layanan display gagal: {e}"))?;
    let audio_udp = adapter
        .bind_udp(AUDIO_SENDER_PORT)
        .await
        .map_err(|e| format!("bind UDP audio gagal: {e}"))?;
    let video_udp = adapter
        .bind_udp(VIDEO_SENDER_PORT)
        .await
        .map_err(|e| format!("bind UDP video gagal: {e}"))?;
    let receiver_ip = adapter.host_ip().to_string();
    let sender_ip = adapter.peer_ip().to_string();
    let audio_port = audio_udp.local_port();
    let video_port = video_udp.local_port();

    // Values mirror a captured Device Hub offer that the device accepted.
    let call_info = CallInfoBlob {
        call_id: 0,
        client_version: 1,
        device_type: "Mac17,7".into(),
        framework_version: "2205.3.1".into(),
        os_version: "25F71".into(),
        device_name: None,
        audio_device_uid: None,
    };
    let client_session_id = uuid::Uuid::new_v4();

    // Audio first: it establishes the screen-sharing session on the device.
    let audio_call_id = uuid::Uuid::new_v4().to_string().to_uppercase();
    let audio_offer = build_screen_audio_offer(&audio_call_id, &call_info)
        .map_err(|e| format!("audio offer gagal: {e}"))?;
    let audio_params = build_start_audio_parameters(
        &receiver_ip,
        audio_port,
        &sender_ip,
        AUDIO_SENDER_PORT,
        audio_offer,
        CLIENT_SUPPORTED_FEATURES,
        client_session_id,
    );
    let audio_answer = client
        .start_media_stream(audio_params)
        .await
        .map_err(|e| format!("Mulai audio stream gagal: {e}"))?;
    let audio_cfg = parse_stream_config(&audio_answer, AUDIO_FALLBACK_RTCP_PORT, 0);

    // Video on the same clientSessionID. Once the audio stream started, any
    // later failure must explicitly release that device-side session before
    // returning; otherwise the next start races the daemon's duplicate-stream
    // cleanup window.
    let call_id = uuid::Uuid::new_v4().to_string().to_uppercase();
    let our_ssrc = uuid::Uuid::new_v4().as_u128() as u32;
    let offer = match build_video_offer(&call_id, &call_info, our_ssrc) {
        Ok(offer) => offer,
        Err(e) => {
            stop_started_stream(&mut client).await;
            return Err(e);
        }
    };
    let params = build_start_video_parameters(
        &receiver_ip,
        video_port,
        &sender_ip,
        VIDEO_SENDER_PORT,
        offer,
        CLIENT_SUPPORTED_FEATURES,
        display_info.display_id,
        client_session_id,
    );
    let video_answer = match client.start_media_stream(params).await {
        Ok(answer) => answer,
        Err(e) => {
            stop_started_stream(&mut client).await;
            return Err(format!("Mulai video stream gagal: {e}"));
        }
    };
    let video_cfg = parse_stream_config(&video_answer, VIDEO_FALLBACK_RTCP_PORT, our_ssrc);

    tracing::info!(
        "media stream up: display={} {}x{} rot={} video rtcp_port={} our_ssrc={:#x} device_ssrc={:#x} audio rtcp_port={} audio_ssrc={:#x}/device={:#x}",
        display_info.display_id,
        display_info.width,
        display_info.height,
        display_info.rotation,
        video_cfg.rtcp_port,
        video_cfg.our_ssrc,
        video_cfg.device_ssrc,
        audio_cfg.rtcp_port,
        audio_cfg.our_ssrc,
        audio_cfg.device_ssrc
    );

    // Only publish the new display geometry once every fallible handshake
    // succeeded; a failed start must not leave a stale display installed.
    let stream = video.start_stream(
        display_info.width,
        display_info.height,
        display_info.rotation,
    );
    let (stop_tx, stop_rx) = watch::channel(false);
    let video_udp = Arc::new(video_udp);
    let audio_udp = Arc::new(audio_udp);
    let video_shared = Arc::new(Mutex::new(VideoShared {
        our_ssrc: video_cfg.our_ssrc,
        device_ssrc: video_cfg.device_ssrc,
        last_datagram: Some(Instant::now()),
        ..Default::default()
    }));
    let audio_shared = Arc::new(Mutex::new(AudioShared::default()));
    // Audio forwarding: AAC-ELD decode stays gated until startup automation
    // unlocks the phone and applies brightness/volume floors. The WASAPI
    // playback thread is created lazily by `AudioGate::enable`.
    let audio_gate = Arc::new(AudioGate::new());
    let decoder_alive = Arc::new(AtomicBool::new(true));
    let decoder_threads = std::thread::available_parallelism()
        .map(|n| n.get().saturating_sub(1).clamp(1, 4))
        .unwrap_or(1);
    let software_decoder = SoftwareDecoder::start(
        video.clone(),
        stream,
        Arc::new(AtomicBool::new(false)),
        decoder_alive.clone(),
        decoder_threads,
    );

    let tasks = vec![
        tokio::spawn(video_recv_loop(
            video_udp.clone(),
            video_shared.clone(),
            video_cfg,
            stop_rx.clone(),
            software_decoder,
        )),
        tokio::spawn(rctl_loop(
            video_udp.clone(),
            video_shared.clone(),
            video_cfg,
            stop_rx.clone(),
        )),
        tokio::spawn(video_liveness_loop(
            video_udp.clone(),
            video_shared.clone(),
            video_cfg,
            stop_rx.clone(),
        )),
        tokio::spawn(watchdog_loop(
            video_shared.clone(),
            events,
            stop_rx.clone(),
            generation,
        )),
        tokio::spawn(audio_recv_loop(
            audio_udp.clone(),
            audio_shared.clone(),
            audio_gate.clone(),
            stop_rx.clone(),
        )),
        tokio::spawn(audio_liveness_loop(
            audio_udp.clone(),
            audio_shared.clone(),
            audio_cfg,
            stop_rx.clone(),
        )),
        tokio::spawn(rotation_loop(
            session.clone(),
            rotation,
            video.clone(),
            stream,
            stop_rx,
        )),
    ];

    Ok(MediaHandle {
        stop_tx,
        tasks,
        client,
        video,
        stream,
        decoder_alive,
        audio: audio_gate,
    })
}

/// Releases a device-side stream that was started on `client` but whose
/// bring-up failed before a `MediaHandle` existed. Bounded so a dead tunnel
/// cannot hang the engine loop during error cleanup.
async fn stop_started_stream(client: &mut DisplayServiceClient<Box<dyn ReadWrite>>) {
    let _ = tokio::time::timeout(STOP_MEDIA_TIMEOUT, client.stop_media_stream()).await;
}

impl MediaHandle {
    /// Unlocks PC audio forwarding once startup automation has completed.
    /// Idempotent: repeated unlocks on one stream leave the same player alive.
    pub fn enable_audio(&self) {
        self.audio.enable();
    }

    /// Ordered teardown: release the device session, stop the tasks, then
    /// drop the last frame so no stale screen can be painted.
    pub async fn stop(mut self) {
        let _ = tokio::time::timeout(STOP_MEDIA_TIMEOUT, self.client.stop_media_stream()).await;
        self.decoder_alive.store(false, Ordering::Release);
        let _ = self.stop_tx.send(true);
        for mut task in self.tasks.drain(..) {
            if tokio::time::timeout(TASK_JOIN_TIMEOUT, &mut task)
                .await
                .is_err()
            {
                task.abort();
            }
        }
        self.audio.stop();
        self.video.clear_stream(self.stream);
    }
}

#[allow(clippy::too_many_arguments)]
async fn video_recv_loop(
    video_udp: Arc<UdpSocketHandle>,
    shared: Arc<Mutex<VideoShared>>,
    cfg: StreamConfig,
    mut stop: watch::Receiver<bool>,
    software: SoftwareDecoder,
) {
    let mut depacketizer = HevcDepacketizer::new();
    let mut last_seq: Option<u16> = None;
    let mut au_corrupt = false;
    let mut current_au: Vec<Vec<u8>> = Vec::new();
    let mut au_is_key = false;
    let mut needs_key = true;
    let mut needs_key_since: Option<Instant> = None;
    let mut fir_seq: u8 = 0;
    let mut last_idr: Option<Instant> = None;
    let mut cur_frame_pkts: u32 = 0;
    let mut nals: Vec<Vec<u8>> = Vec::new();

    loop {
        let datagram = tokio::select! {
            _ = stop.changed() => break,
            res = video_udp.recv() => match res {
                Ok(dg) => dg,
                Err(e) => {
                    tracing::warn!("video udp recv berhenti: {e}");
                    break;
                }
            }
        };
        let data = &datagram.data;
        // RTCP sender reports also count for the watchdog: they keep arriving
        // while the screen is idle.
        if let Ok(mut s) = shared.lock() {
            s.last_datagram = Some(Instant::now());
        }
        if is_rtcp(data) {
            continue;
        }
        let Some(pkt) = RtpPacket::parse(data) else {
            continue;
        };
        let seq = pkt.sequence_number;
        let ts = pkt.timestamp;

        // Any sequence gap discards the in-flight FU buffer and marks the
        // whole access unit corrupt so it is dropped at the next marker.
        if let Some(prev) = last_seq {
            if seq != prev.wrapping_add(1) {
                depacketizer.clear_partial();
                au_corrupt = true;
            }
            if seq.wrapping_sub(prev) < 0x8000 {
                last_seq = Some(seq);
            }
        } else {
            last_seq = Some(seq);
        }

        cur_frame_pkts = cur_frame_pkts.saturating_add(1);
        if let Ok(mut s) = shared.lock() {
            s.packets_received = s.packets_received.saturating_add(1);
            s.last_ts = ts;
            s.highest_seq = extend_sequence(s.highest_seq, seq);
            if s.device_ssrc == 0 {
                s.device_ssrc = pkt.ssrc;
            }
        }

        nals.clear();
        depacketizer.push_payload(pkt.payload, &mut nals);
        for nal in &nals {
            if hevc::is_keyframe_nal(nal) {
                au_is_key = true;
            }
            current_au.push(nal.clone());
        }

        if !pkt.marker {
            continue;
        }

        // One ACK per coded frame, sent inline like Xcode's mirror.
        let ack = build_frame_ack(cfg.our_ssrc, ts);
        let _ = video_udp.send_to(cfg.rtcp_port, ack).await;
        if let Ok(mut s) = shared.lock() {
            s.last_frame_pkts = cur_frame_pkts as u16;
        }
        cur_frame_pkts = 0;

        let was_desynced = needs_key;
        if au_corrupt {
            needs_key = true;
        } else if !current_au.is_empty() && au_is_key {
            if depacketizer.has_parameter_sets() {
                // The software decoder rebuilds itself on every IRAP, so the
                // key access unit carries the parameter sets it needs.
                if software.send(&current_au) {
                    needs_key = false;
                    if was_desynced {
                        tracing::debug!("HEVC keyframe accepted, decoder in sync");
                    }
                } else {
                    // The key itself was dropped behind queued deltas; stay
                    // desynchronised and ask for another one.
                    tracing::debug!("HEVC key access unit dropped: decoder queue full");
                    needs_key = true;
                }
            } else {
                // A key without full parameter sets cannot start the decoder;
                // hold and ask again.
                needs_key = true;
            }
        } else if !current_au.is_empty() && !needs_key && !software.send(&current_au) {
            // A dropped reference frame poisons every following delta in
            // rust_h265 without raising a decode error. Mark the stream
            // desynchronised before the next AU so it resumes on a fresh IDR
            // instead of painting corrupted frames.
            tracing::debug!("HEVC delta dropped: decoder queue full, requesting IDR");
            needs_key = true;
        }
        // The software decoder lost sync (corrupt reference chain): request
        // an IDR and resume on the next keyframe.
        if software.take_need_key() {
            tracing::debug!("software HEVC decoder lost sync, requesting IDR");
            needs_key = true;
        }
        if needs_key {
            let since = *needs_key_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= RESYNC_TIMEOUT {
                tracing::warn!(
                    "HEVC resync timed out after {:.1}s without a keyframe; restarting stream",
                    since.elapsed().as_secs_f64()
                );
                break;
            }
            // Re-arm while desynchronised: one FIR/PLI can be lost and the
            // encoder ignores a form it does not implement. Rate-limited by
            // `IDR_MIN_INTERVAL` inside `drop_requests_idr`.
            drop_requests_idr(
                &video_udp,
                cfg.rtcp_port,
                &shared,
                &mut fir_seq,
                &mut last_idr,
            )
            .await;
        } else {
            needs_key_since = None;
        }

        current_au.clear();
        au_is_key = false;
        au_corrupt = false;
    }
}

async fn drop_requests_idr(
    video_udp: &UdpSocketHandle,
    rtcp_port: u16,
    shared: &Arc<Mutex<VideoShared>>,
    fir_seq: &mut u8,
    last_idr: &mut Option<Instant>,
) {
    let now = Instant::now();
    if last_idr.is_some_and(|t| now.duration_since(t) < IDR_MIN_INTERVAL) {
        return;
    }
    let (highest_seq, own_ssrc, device_ssrc) = match shared.lock() {
        Ok(s) => (s.highest_seq, s.our_ssrc, s.device_ssrc),
        Err(_) => return,
    };
    if own_ssrc == 0 || device_ssrc == 0 {
        return;
    }
    let blocks = [ReportBlock {
        source_ssrc: device_ssrc,
        highest_seq,
        ..Default::default()
    }];
    let seq = *fir_seq;
    let pkt = build_keyframe_request(own_ssrc, CNAME, device_ssrc, &blocks, seq);
    *fir_seq = fir_seq.wrapping_add(1);
    *last_idr = Some(now);
    if video_udp.send_to(rtcp_port, pkt).await.is_ok() {
        tracing::debug!("HEVC keyframe requested (fir_seq={seq})");
    }
}

async fn rctl_loop(
    video_udp: Arc<UdpSocketHandle>,
    shared: Arc<Mutex<VideoShared>>,
    cfg: StreamConfig,
    mut stop: watch::Receiver<bool>,
) {
    let start = tokio::time::Instant::now() + RCTL_INTERVAL;
    let mut ticker = tokio::time::interval_at(start, RCTL_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut tick: u64 = 0;
    loop {
        tokio::select! {
            _ = stop.changed() => break,
            _ = ticker.tick() => {}
        }
        let (packets, ts, last_frame_pkts) = match shared.lock() {
            Ok(s) => (s.packets_received, s.last_ts, s.last_frame_pkts),
            Err(_) => break,
        };
        if packets == 0 || cfg.our_ssrc == 0 {
            continue;
        }
        if tick.is_multiple_of(2) {
            let pkt = build_rctl_packet(cfg.our_ssrc, ts, last_frame_pkts, packets);
            let _ = video_udp.send_to(cfg.rtcp_port, pkt.to_vec()).await;
        }
        tick = tick.wrapping_add(1);
    }
}

async fn video_liveness_loop(
    video_udp: Arc<UdpSocketHandle>,
    shared: Arc<Mutex<VideoShared>>,
    cfg: StreamConfig,
    mut stop: watch::Receiver<bool>,
) {
    let start = tokio::time::Instant::now() + RTCP_INTERVAL;
    let mut ticker = tokio::time::interval_at(start, RTCP_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = stop.changed() => break,
            _ = ticker.tick() => {}
        }
        let (packets, highest_seq, device_ssrc) = match shared.lock() {
            Ok(s) => (s.packets_received, s.highest_seq, s.device_ssrc),
            Err(_) => break,
        };
        if packets == 0 || cfg.our_ssrc == 0 || device_ssrc == 0 {
            continue;
        }
        let blocks = [ReportBlock {
            source_ssrc: device_ssrc,
            highest_seq,
            ..Default::default()
        }];
        let pkt = build_liveness(cfg.our_ssrc, CNAME, &blocks);
        if video_udp.send_to(cfg.rtcp_port, pkt).await.is_err() {
            break;
        }
    }
}

async fn audio_recv_loop(
    audio_udp: Arc<UdpSocketHandle>,
    shared: Arc<Mutex<AudioShared>>,
    audio_gate: Arc<AudioGate>,
    mut stop: watch::Receiver<bool>,
) {
    let mut decoder = AudioDecoder::new();
    loop {
        let datagram = tokio::select! {
            _ = stop.changed() => break,
            res = audio_udp.recv() => match res {
                Ok(dg) => dg,
                Err(_) => break,
            }
        };
        let data = &datagram.data;
        if is_rtcp(data) {
            continue;
        }
        let Some(pkt) = RtpPacket::parse(data) else {
            continue;
        };
        if let Ok(mut s) = shared.lock() {
            s.packets_received = s.packets_received.saturating_add(1);
            s.highest_seq = extend_sequence(s.highest_seq, pkt.sequence_number);
        }
        let Some(au) = audio_payload(data) else {
            continue;
        };
        let Some(samples) = decoder.decode(au) else {
            continue;
        };
        // drop while gated or on backpressure: never block the RTP loop
        let _ = audio_gate.push(samples);
    }
}

/// Returns the RTP audio payload (after the fixed 12-byte header), skipping
/// CSRC identifiers and header extensions when the RTP header requests them.
fn audio_payload(datagram: &[u8]) -> Option<&[u8]> {
    if is_rtcp(datagram) || datagram.len() < RTP_HEADER_LEN {
        return None;
    }
    let first = datagram[0];
    if first >> 6 != 2 {
        return None;
    }
    let mut offset = RTP_HEADER_LEN + 4 * usize::from(first & 0x0F);
    if offset > datagram.len() {
        return None;
    }
    if first & 0x10 != 0 {
        if offset + 4 > datagram.len() {
            return None;
        }
        let ext_words = u16::from_be_bytes([datagram[offset + 2], datagram[offset + 3]]) as usize;
        offset += 4 + 4 * ext_words;
        if offset > datagram.len() {
            return None;
        }
    }
    let payload = &datagram[offset..];
    if payload.is_empty() {
        None
    } else {
        Some(payload)
    }
}

async fn audio_liveness_loop(
    audio_udp: Arc<UdpSocketHandle>,
    shared: Arc<Mutex<AudioShared>>,
    cfg: StreamConfig,
    mut stop: watch::Receiver<bool>,
) {
    // Unconditional from loop start: the device reaps an audio session with no
    // RR after ~20 s, and the screen is usually silent right after start.
    if cfg.our_ssrc == 0 || cfg.device_ssrc == 0 {
        return;
    }
    let start = tokio::time::Instant::now() + RTCP_INTERVAL;
    let mut ticker = tokio::time::interval_at(start, RTCP_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = stop.changed() => break,
            _ = ticker.tick() => {}
        }
        let highest_seq = match shared.lock() {
            Ok(s) => s.highest_seq,
            Err(_) => break,
        };
        let blocks = [ReportBlock {
            source_ssrc: cfg.device_ssrc,
            highest_seq,
            ..Default::default()
        }];
        let pkt = build_liveness(cfg.our_ssrc, CNAME, &blocks);
        if audio_udp.send_to(cfg.rtcp_port, pkt).await.is_err() {
            break;
        }
    }
}

async fn watchdog_loop(
    shared: Arc<Mutex<VideoShared>>,
    events: UnboundedSender<MediaEvent>,
    mut stop: watch::Receiver<bool>,
    generation: u64,
) {
    let start = tokio::time::Instant::now() + WATCHDOG_INTERVAL;
    let mut ticker = tokio::time::interval_at(start, WATCHDOG_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = stop.changed() => break,
            _ = ticker.tick() => {}
        }
        let last = shared.lock().ok().and_then(|s| s.last_datagram);
        let Some(last) = last else { continue };
        if last.elapsed().as_secs_f64() >= STALL_SECS {
            let _ = events.send(MediaEvent::Stalled { generation });
            break;
        }
    }
}

async fn rotation_loop(
    session: Session,
    rotation: Arc<AtomicI32>,
    video: VideoBus,
    stream: u64,
    mut stop: watch::Receiver<bool>,
) {
    let start = tokio::time::Instant::now() + ROTATION_INTERVAL;
    let mut ticker = tokio::time::interval_at(start, ROTATION_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = stop.changed() => break,
            _ = ticker.tick() => {}
        }
        let result = tokio::select! {
            _ = stop.changed() => break,
            res = input::query_display_info(&session) => res,
        };
        match result {
            Ok(info) => {
                let previous = rotation.swap(info.rotation, Ordering::Relaxed);
                if previous != info.rotation {
                    video.set_rotation(stream, info.rotation);
                }
            }
            Err(e) => tracing::debug!("poll rotasi gagal: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequence_extends_through_wrap() {
        assert_eq!(extend_sequence(0, 0), 0);
        assert_eq!(extend_sequence(0, 0xFFFF), 0xFFFF);
        assert_eq!(extend_sequence(0xFFFF, 1), 0x1_0001);
        // A jump of exactly half the sequence space without wrapping is
        // rejected by the RFC 3550 forward heuristic.
        assert_eq!(extend_sequence(0xFFFF, 0x8000), 0xFFFF);
        assert_eq!(extend_sequence(0x1_FFFE, 0xFFFE), 0x1_FFFE);
        assert_eq!(extend_sequence(0x1_FFFE, 0xFFFF), 0x1_FFFF);
        assert_eq!(extend_sequence(0x1_FFFF, 0x0000), 0x2_0000);
    }

    #[test]
    fn late_and_duplicate_packets_do_not_move_highest() {
        let highest = 0x1_0005;
        assert_eq!(extend_sequence(highest, 1), highest);
        assert_eq!(extend_sequence(highest, 3), highest);
        assert_eq!(extend_sequence(highest, 5), highest);
        assert_eq!(extend_sequence(highest, 6), 0x1_0006);
        // An "ahead" jump within the same cycle is accepted like RFC 3550's
        // heuristic in pymobiledevice3; a wrap-sized backward jump is not.
        assert_eq!(extend_sequence(0x100, 0x9000), 0x9000);
        assert_eq!(extend_sequence(0x100, 0x20), 0x100);
    }

    #[test]
    fn rctl_matches_xcode_layout() {
        let pkt = build_rctl_packet(0xAABB_CCDD, 0x1234_5678, 4, 0x1_2345);
        assert_eq!(&pkt[0..4], &[0x80, 0xCC, 0x00, 0x07]);
        assert_eq!(&pkt[4..8], &0xAABB_CCDDu32.to_be_bytes());
        assert_eq!(&pkt[8..12], b"RCTL");
        assert_eq!(&pkt[12..16], &0x8500_0004u32.to_be_bytes());
        // w2 = (ts >> 8) << 16 = 0x3456_0000
        assert_eq!(&pkt[16..20], &[0x34, 0x56, 0x00, 0x00]);
        // w3 = packets in the last frame
        assert_eq!(&pkt[20..24], &[0x00, 0x00, 0x00, 0x04]);
        // w4 = (ts / 24) in the high half: 0x12345678 / 24 = 0xC22E45 -> low 16 bits 0x2E45_0000
        assert_eq!(&pkt[24..28], &[0x2E, 0x45, 0x00, 0x00]);
        // w5 = low 16 bits of received packets | 0xEA61
        assert_eq!(&pkt[28..32], &[0x23, 0x45, 0xEA, 0x61]);
    }

    fn answer_with_config(cfg: plist::Dictionary) -> plist::Value {
        let mut connection = plist::Dictionary::new();
        connection.insert("streamConfig".into(), plist::Value::Dictionary(cfg));
        let mut root = plist::Dictionary::new();
        root.insert("connection".into(), plist::Value::Dictionary(connection));
        plist::Value::Dictionary(root)
    }

    #[test]
    fn stream_config_reads_device_perspective_fields() {
        let mut cfg = plist::Dictionary::new();
        cfg.insert("SourcePort".into(), 50001u64.into());
        cfg.insert("LocalSSRC".into(), 0x1111_2222u64.into());
        cfg.insert("RemoteSSRC".into(), 0x3333_4444u64.into());
        let parsed = parse_stream_config(&answer_with_config(cfg), 50001, 0xAAAA);
        assert_eq!(
            parsed,
            StreamConfig {
                rtcp_port: 50001,
                our_ssrc: 0x3333_4444,
                device_ssrc: 0x1111_2222,
            }
        );
    }

    #[test]
    fn stream_config_falls_back_when_fields_missing() {
        let mut cfg = plist::Dictionary::new();
        cfg.insert("SourcePort".into(), 0u64.into());
        let parsed = parse_stream_config(&answer_with_config(cfg), 50000, 0xAAAA);
        assert_eq!(
            parsed,
            StreamConfig {
                rtcp_port: 50000,
                our_ssrc: 0xAAAA,
                device_ssrc: 0,
            }
        );
        let empty = plist::Value::Dictionary(plist::Dictionary::new());
        let parsed = parse_stream_config(&empty, 50001, 7);
        assert_eq!(parsed.rtcp_port, 50001);
        assert_eq!(parsed.our_ssrc, 7);
        assert_eq!(parsed.device_ssrc, 0);
    }

    fn read_varint(buf: &[u8], pos: &mut usize) -> u64 {
        let mut value = 0u64;
        let mut shift = 0;
        loop {
            let byte = buf[*pos];
            *pos += 1;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return value;
            }
            shift += 7;
        }
    }

    /// Returns the field number and payload of the next length-delimited
    /// field, skipping varint fields. `None` once the buffer is exhausted.
    fn len_field<'a>(buf: &'a [u8], pos: &mut usize) -> Option<(u32, &'a [u8])> {
        while *pos < buf.len() {
            let tag = read_varint(buf, pos);
            let field = (tag >> 3) as u32;
            match tag & 7 {
                0 => {
                    read_varint(buf, pos);
                }
                2 => {
                    let len = read_varint(buf, pos) as usize;
                    let bytes = &buf[*pos..*pos + len];
                    *pos += len;
                    return Some((field, bytes));
                }
                other => panic!("unexpected wire type {other}"),
            }
        }
        None
    }

    #[test]
    fn video_offer_enables_rtcp_feedback() {
        let info = CallInfoBlob {
            call_id: 1,
            client_version: 1,
            device_type: "Mac17,7".into(),
            framework_version: "2205.3.1".into(),
            os_version: "25F71".into(),
            device_name: None,
            audio_device_uid: None,
        };
        let offer = build_video_offer("CALL-ID", &info, 0x1234_5678).unwrap();
        let value: plist::Value = plist::from_bytes(&offer).unwrap();
        let dict = value.as_dictionary().unwrap();
        assert_eq!(
            dict.get("avcMediaStreamNegotiatorMode")
                .and_then(plist::Value::as_unsigned_integer),
            Some(NEGOTIATOR_MODE_COREDEVICE_SCREEN as u64)
        );
        assert_eq!(
            dict.get("avcMediaStreamOptionCallID")
                .and_then(plist::Value::as_string),
            Some("CALL-ID")
        );
        let blob = dict
            .get("avcMediaStreamNegotiatorMediaBlob")
            .and_then(plist::Value::as_data)
            .unwrap();
        let mut raw = Vec::new();
        std::io::Read::read_to_end(&mut flate2::read::ZlibDecoder::new(blob), &mut raw).unwrap();
        // Top-level field 5 is VideoSettings; its field 2 is allowRTCPFB.
        let mut pos = 0;
        let mut video = None;
        while let Some((field, bytes)) = len_field(&raw, &mut pos) {
            if field == 5 {
                video = Some(bytes);
            }
        }
        let video = video.expect("VideoSettings field present");
        let mut pos = 0;
        let mut rtcp_fb = None;
        loop {
            if pos >= video.len() {
                break;
            }
            let tag = read_varint(video, &mut pos);
            let field = (tag >> 3) as u32;
            let wire = tag & 7;
            match wire {
                0 => {
                    let v = read_varint(video, &mut pos);
                    if field == 2 {
                        rtcp_fb = Some(v);
                    }
                }
                2 => {
                    let len = read_varint(video, &mut pos) as usize;
                    pos += len;
                }
                other => panic!("unexpected wire type {other}"),
            }
        }
        assert_eq!(rtcp_fb, Some(1), "allowRTCPFB must be enabled for FIR");
        // The offer must still carry the uuid SSRC in VideoSettings field 1.
        let mut pos = 0;
        assert_eq!(read_varint(video, &mut pos), 1 << 3);
        assert_eq!(read_varint(video, &mut pos), 0x1234_5678);
    }
}
