//! Audio forwarding: AAC-ELD decode and Windows WASAPI playback.
//!
//! The CoreDevice audio stream is AAC-ELD at 48 kHz stereo, 480 samples per
//! frame (10 ms, 1920 bytes of s16le PCM if converted), per pymobiledevice3
//! `remote/core_device/{aac_eld.py,screen_stream.py}`. Apple's
//! `AudioSpecificConfig` for it is `F8 E6 40 00`; the device leaves
//! `frameLengthFlag` (byte 2 bit 4, `0x10`) clear even though every access unit
//! carries 480 samples, so the decoder is configured with the flag set
//! (`F8 E6 50 00`, the same `asc[2] |= 0x10` pymobiledevice3 applies for libav)
//! to match the real frame length.
//!
//! PCM goes into a bounded queue (24 frames = 240 ms of jitter headroom, the
//! same depth pymobiledevice3's `AudioQueuePlayer` uses). When the queue is
//! full the newest frame is dropped rather than blocking the RTP receive loop;
//! audio glitches are preferable to stalling the UDP reader.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusty_aac::AacDecoder;
use wasapi::{
    DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat,
};
use windows_sys::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u16 = 2;
pub const AUDIO_FRAME_SAMPLES: u16 = 480;
/// AudioSpecificConfig for AAC-ELD 48 kHz stereo with the 480-sample frame flag.
pub const AUDIO_ASC: [u8; 4] = [0xF8, 0xE6, 0x50, 0x00];
/// Queue depth in decoded frames; 24 x 10 ms = 240 ms of jitter headroom.
pub const AUDIO_QUEUE_FRAMES: usize = 24;
const DECODER_RECREATE_THRESHOLD: u32 = 5;
const PLAYBACK_POLL: Duration = Duration::from_millis(5);

/// Stream-level AAC-ELD decoder. A failed access unit leaves the decoder
/// usable; after `DECODER_RECREATE_THRESHOLD` consecutive failures the
/// decoder is rebuilt from scratch, mirroring pymobiledevice3's handling of
/// volume-change packets AudioToolbox rejects permanently.
pub struct AudioDecoder {
    inner: Option<AacDecoder>,
    consecutive_errors: u32,
}

impl AudioDecoder {
    pub fn new() -> Self {
        let inner = match AacDecoder::with_config_bytes(&AUDIO_ASC) {
            Ok(decoder) => Some(decoder),
            Err(e) => {
                tracing::warn!("audio decoder configuration ditolak: {e}");
                None
            }
        };
        Self {
            inner,
            consecutive_errors: 0,
        }
    }

    /// Decodes one AAC-ELD access unit into interleaved 48 kHz stereo f32
    /// samples. Returns `None` for rejected or empty frames.
    pub fn decode(&mut self, au: &[u8]) -> Option<Vec<f32>> {
        let decoder = self.inner.as_mut()?;
        match decoder.decode(au, None) {
            Ok(frame) => {
                self.consecutive_errors = 0;
                if frame.channels != AUDIO_CHANNELS || frame.sample_rate != AUDIO_SAMPLE_RATE {
                    tracing::debug!(
                        "audio frame layout tak terduga: {} Hz, {} kanal",
                        frame.sample_rate,
                        frame.channels
                    );
                    return None;
                }
                let channels = usize::from(frame.channels);
                let expected = usize::from(AUDIO_FRAME_SAMPLES) * channels;
                let samples = frame.samples.len() / channels * channels;
                if samples == 0 {
                    return None;
                }
                let mut samples = frame.samples;
                if samples.len() != expected {
                    // ELD frames are fixed 480 samples per channel; a different
                    // length means the access unit was misaligned or truncated.
                    tracing::debug!(
                        "audio frame {} sampel, diharapkan {expected}",
                        samples.len()
                    );
                }
                samples.truncate(samples.len() / channels * channels);
                Some(samples)
            }
            Err(e) => {
                self.consecutive_errors = self.consecutive_errors.saturating_add(1);
                tracing::debug!("audio AU ditolak ({}): {e}", self.consecutive_errors);
                if self.consecutive_errors >= DECODER_RECREATE_THRESHOLD {
                    tracing::warn!("audio decoder dibuat ulang setelah error berturut-turut");
                    self.inner = AacDecoder::with_config_bytes(&AUDIO_ASC).ok();
                    self.consecutive_errors = 0;
                }
                None
            }
        }
    }
}

/// Non-blocking hand-off to the playback thread. Returns false when the queue
/// is full or the output thread is gone; the caller drops that frame.
pub fn push_frame(tx: &SyncSender<Vec<f32>>, samples: Vec<f32>) -> bool {
    tx.try_send(samples).is_ok()
}

struct ComGuard;

impl ComGuard {
    fn init() -> Result<Self, String> {
        // MTA is required for WASAPI objects created on this thread. S_OK and
        // S_FALSE both count as initialized and need one matching uninit.
        let hr = unsafe { CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32) };
        if hr >= 0 {
            Ok(Self)
        } else {
            Err(format!("CoInitializeEx gagal: 0x{:08X}", hr as u32))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

/// Owns the audio queue and the playback thread. Dropping it without `stop`
/// leaves the thread to observe the closed channel; always use `stop` so the
/// WASAPI stream is stopped in order.
pub struct AudioPlayer {
    tx: SyncSender<Vec<f32>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl AudioPlayer {
    pub fn start() -> Self {
        let (tx, rx) = sync_channel::<Vec<f32>>(AUDIO_QUEUE_FRAMES);
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let thread = std::thread::Builder::new()
            .name("ifluent-audio".into())
            .spawn(move || {
                if let Err(e) = playback_loop(rx, &thread_stop) {
                    tracing::warn!("audio output berhenti: {e}");
                }
            })
            .ok();
        Self { tx, stop, thread }
    }

    pub fn try_push(&self, samples: Vec<f32>) -> bool {
        push_frame(&self.tx, samples)
    }

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Gates decoded audio until the startup automation has proven the iPhone is
/// unlocked and its brightness/volume floors were applied. The playback thread
/// and WASAPI stream are only created on the first `enable`, so a session
/// paused/idle or still locked never forwards audio.
pub struct AudioGate {
    state: Mutex<AudioGateState>,
}

struct AudioGateState {
    player: Option<AudioPlayer>,
    enabled: bool,
}

impl AudioGate {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(AudioGateState {
                player: None,
                enabled: false,
            }),
        }
    }

    #[cfg(test)]
    pub fn enabled(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .enabled
    }

    pub fn enable(&self) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.enabled {
            return true;
        }
        state.player = Some(AudioPlayer::start());
        state.enabled = true;
        true
    }

    pub fn push(&self, samples: Vec<f32>) -> bool {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state.enabled {
            return false;
        }
        state
            .player
            .as_ref()
            .is_some_and(|player| player.try_push(samples))
    }

    pub fn stop(&self) {
        let player = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.enabled = false;
            state.player.take()
        };
        if let Some(player) = player {
            player.stop();
        }
    }
}

impl Drop for AudioGate {
    fn drop(&mut self) {
        self.stop();
    }
}

fn playback_loop(rx: Receiver<Vec<f32>>, stop: &AtomicBool) -> Result<(), String> {
    let _com = ComGuard::init()?;
    let enumerator = DeviceEnumerator::new().map_err(|e| format!("enumerasi perangkat audio: {e}"))?;
    let device = enumerator
        .get_default_device(Direction::Render)
        .map_err(|e| format!("perangkat output default tidak ada: {e}"))?;
    let mut client = device
        .get_iaudioclient()
        .map_err(|e| format!("buka audio client: {e}"))?;
    let format = WaveFormat::new(
        32,
        32,
        SampleType::Float,
        AUDIO_SAMPLE_RATE as usize,
        usize::from(AUDIO_CHANNELS),
        None,
    );
    let (default_period, _) = client
        .get_device_period()
        .map_err(|e| format!("baca periode perangkat: {e}"))?;
    let mode = StreamMode::PollingShared {
        autoconvert: true,
        buffer_duration_hns: default_period,
    };
    client
        .initialize_client(&format, Direction::Render, mode, None)
        .map_err(|e| format!("inisialisasi shared stream: {e}"))?;
    let render = client
        .get_audiorenderclient()
        .map_err(|e| format!("buka render client: {e}"))?;
    client.start_stream().map_err(|e| format!("mulai stream audio: {e}"))?;

    let channels = usize::from(AUDIO_CHANNELS);
    let block_align = channels * std::mem::size_of::<f32>();
    let mut pending: VecDeque<f32> = VecDeque::new();
    let mut out: Vec<f32> = Vec::new();
    let mut disconnects = 0usize;
    let result = loop {
        if stop.load(Ordering::Relaxed) {
            break Ok(());
        }
        let space = match client.get_available_space_in_frames() {
            Ok(n) => n as usize,
            Err(e) => break Err(format!("baca ruang buffer: {e}")),
        };
        if space == 0 {
            std::thread::sleep(PLAYBACK_POLL);
            continue;
        }
        loop {
            match rx.try_recv() {
                Ok(chunk) => pending.extend(chunk),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    disconnects += 1;
                    break;
                }
            }
        }
        out.clear();
        out.resize(space * channels, 0.0);
        let take = pending.len().min(out.len());
        for (dst, src) in out.iter_mut().zip(pending.drain(..take)) {
            *dst = src;
        }
        let mut bytes = Vec::with_capacity(out.len() * std::mem::size_of::<f32>());
        for sample in &out {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        debug_assert_eq!(bytes.len(), space * block_align);
        if let Err(e) = render.write_to_device(&bytes, None) {
            break Err(format!("tulis audio: {e}"));
        }
        if disconnects > 0 && pending.is_empty() {
            break Ok(());
        }
        // Silence writes still pace the loop at the device drain rate; sleep
        // one poll period so a full buffer does not spin.
        if take == 0 {
            std::thread::sleep(PLAYBACK_POLL);
        }
    };
    let _ = client.stop_stream();
    let _ = client.reset_stream();
    drop(render);
    drop(client);
    drop(device);
    drop(enumerator);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asc_is_aac_eld_48k_stereo_480() {
        let cfg = rusty_aac::config::parse(&AUDIO_ASC).expect("ASC valid");
        assert_eq!(cfg.object_type, rusty_aac::config::aot::ER_AAC_ELD);
        assert_eq!(cfg.sample_rate, AUDIO_SAMPLE_RATE);
        assert_eq!(cfg.channels(), usize::from(AUDIO_CHANNELS));
        assert_eq!(cfg.frame_length, usize::from(AUDIO_FRAME_SAMPLES));
        assert!(!cfg.sbr);
    }

    #[test]
    fn decoder_output_rate_is_48k() {
        let decoder = AacDecoder::with_config_bytes(&AUDIO_ASC).expect("decoder");
        assert_eq!(decoder.output_sample_rate(), Some(AUDIO_SAMPLE_RATE));
    }

    #[test]
    fn malformed_audio_does_not_kill_decoder() {
        let mut decoder = AudioDecoder::new();
        for _ in 0..DECODER_RECREATE_THRESHOLD + 2 {
            assert!(decoder.decode(&[0x00, 0x01, 0x02]).is_none());
            assert!(decoder.inner.is_some());
        }
    }

    #[test]
    fn queue_is_bounded_and_drops_newest_on_backpressure() {
        let (tx, rx) = sync_channel::<Vec<f32>>(AUDIO_QUEUE_FRAMES);
        for chunk in 0..AUDIO_QUEUE_FRAMES + 5 {
            let kept = push_frame(&tx, vec![chunk as f32; 4]);
            assert_eq!(kept, chunk < AUDIO_QUEUE_FRAMES);
        }
        let newest: Vec<_> = rx.try_iter().collect();
        assert_eq!(newest.len(), AUDIO_QUEUE_FRAMES);
        assert_eq!(newest.last().map(|c| c[0]), Some((AUDIO_QUEUE_FRAMES - 1) as f32));
    }

    #[test]
    fn audio_geometry_matches_10ms_frames() {
        // 480 stereo samples at 48 kHz = 10 ms per RTP audio packet.
        assert_eq!(
            u32::from(AUDIO_FRAME_SAMPLES) * 1000 / AUDIO_SAMPLE_RATE,
            10
        );
        assert_eq!(AUDIO_QUEUE_FRAMES * 10, 240);
    }

    #[test]
    fn audio_gate_is_lazy_drops_until_enabled_and_stops_cleanly() {
        let gate = AudioGate::new();
        assert!(!gate.enabled());
        assert!(!gate.push(vec![0.0; 8]));
        {
            let state = gate.state.lock().unwrap();
            assert!(state.player.is_none(), "playback thread must not start before enable");
        }
        assert!(gate.enable());
        assert!(gate.enabled());
        assert!(gate.enable(), "enable must be idempotent");
        {
            let state = gate.state.lock().unwrap();
            assert!(state.player.is_some());
        }
        gate.stop();
        assert!(!gate.enabled());
        assert!(!gate.push(vec![0.0; 8]));
        {
            let state = gate.state.lock().unwrap();
            assert!(state.player.is_none());
        }
    }
}
