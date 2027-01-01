//! Software HEVC decoder feeding the in-process [`VideoBus`].
//!
//! Decodes Apple's DisplayService access units with the pure-Rust `rust_h265`
//! decoder and publishes downscaled RGBA frames for the native renderer.
//!
//! Failure policy: a decode error drops decoder sync and raises `need_key`;
//! the RTP loop then requests a fresh IDR and skips deltas until it arrives.
//! Frames are never queued without bound: the AU channel holds four access
//! units and the producer drops deltas when the decoder is behind.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};

use std::sync::Arc;

use rust_h265::{parse_nal, Decoder, Frame, PixelData};

use crate::hevc;
use crate::video::VideoBus;

/// Longest decoded side published to the UI: 1280 px is the 720p tier for a
/// landscape frame and caps a portrait iPhone stream at 590x1280 (~3 MiB
/// RGBA). The device still encodes native resolution; scaling here keeps the
/// UI upload and RGBA allocation at 720p so slow PCs do not fall behind.
pub const MAX_OUTPUT_SIDE: u32 = 1280;

const AU_QUEUE: usize = 4;

/// Handle kept by the media actor. Dropping it ends the decoder worker.
pub struct SoftwareDecoder {
    tx: SyncSender<Vec<Vec<u8>>>,
    need_key: Arc<AtomicBool>,
}

impl SoftwareDecoder {
    /// Starts the worker thread for one display stream token. `need_key` is
    /// raised when the decoder lost sync and the stream must be resynchronised
    /// on a keyframe. `alive` is cleared by the media actor on teardown; the
    /// worker stops publishing as soon as it observes it, and the video bus
    /// independently rejects frames carrying an old stream token.
    pub fn start(
        video: VideoBus,
        stream: u64,
        need_key: Arc<AtomicBool>,
        alive: Arc<AtomicBool>,
        threads: usize,
    ) -> Self {
        let (tx, rx) = sync_channel::<Vec<Vec<u8>>>(AU_QUEUE);
        let worker_need_key = need_key.clone();
        std::thread::Builder::new()
            .name("ifluent-hevc".into())
            .spawn(move || worker(rx, video, stream, worker_need_key, alive, threads))
            .expect("spawn software HEVC decoder thread");
        Self { tx, need_key }
    }

    /// Enqueues one access unit (raw NAL units, trailer already stripped).
    /// Returns false when the queue is full so the caller can drop the AU.
    pub fn send(&self, nals: &[Vec<u8>]) -> bool {
        self.tx.try_send(nals.to_vec()).is_ok()
    }

    /// Takes and clears the resynchronisation request.
    pub fn take_need_key(&self) -> bool {
        self.need_key.swap(false, Ordering::Relaxed)
    }
}

fn is_irap(nal: &[u8]) -> bool {
    hevc::is_keyframe_nal(nal)
}

fn worker(
    rx: Receiver<Vec<Vec<u8>>>,
    video: VideoBus,
    stream: u64,
    need_key: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    threads: usize,
) {
    let mut decoder: Option<Decoder> = None;
    while let Ok(nals) = rx.recv() {
        if !alive.load(Ordering::Acquire) {
            break;
        }
        let key = nals.iter().any(|n| is_irap(n));
        if key {
            // A keyframe starts a fresh coded video sequence: rebuild the
            // decoder so no reference state from before the gap survives.
            decoder = Some(Decoder::new().with_display_order().with_threads(threads));
        }
        let Some(dec) = decoder.as_mut() else {
            continue;
        };
        let mut failed = false;
        let mut outputs: Vec<Frame> = Vec::new();
        for raw in &nals {
            let Some(nal) = parse_nal(raw) else {
                continue;
            };
            match dec.decode_nal(&nal) {
                Ok(_) => {}
                Err(e) => {
                    tracing::debug!("software HEVC decode error: {e}");
                    failed = true;
                    break;
                }
            }
            while let Some(frame) = dec.next_output() {
                outputs.push(frame);
            }
        }
        if !failed {
            while let Some(err) = dec.next_error() {
                tracing::debug!("software HEVC worker error: {err}");
                failed = true;
            }
        }
        if failed {
            decoder = None;
            need_key.store(true, Ordering::Relaxed);
            continue;
        }
        if !alive.load(Ordering::Acquire) {
            continue;
        }
        for frame in &outputs {
            match yuv_to_rgba_scaled(frame, MAX_OUTPUT_SIDE) {
                Some((w, h, rgba)) => video.publish_frame(stream, w, h, rgba),
                None => tracing::debug!(
                    "software HEVC: unsupported frame {}x{} depth={} chroma={}",
                    frame.width,
                    frame.height,
                    frame.bit_depth,
                    frame.chroma_format_idc
                ),
            }
        }
    }
}

fn sample(plane: &PixelData, x: usize, y: usize, stride: usize) -> i32 {
    let v = match plane {
        PixelData::U8(p) => p[y * stride + x] as u32,
        PixelData::U16(p) => p[y * stride + x] as u32,
    };
    v as i32
}

fn plane_shift(bit_depth: u8) -> u32 {
    bit_depth.saturating_sub(8) as u32
}

/// BT.709 limited-range Y'CbCr to 8-bit RGB, clamped. Inputs are already
/// reduced to 8-bit code values.
fn yuv_to_rgb(y: i32, cb: i32, cr: i32) -> [u8; 3] {
    let c = (y - 16).max(0);
    let d = cb - 128;
    let e = cr - 128;
    let r = (298 * c + 459 * e + 128) >> 8;
    let g = (298 * c - 55 * d - 136 * e + 128) >> 8;
    let b = (298 * c + 541 * d + 128) >> 8;
    [r.clamp(0, 255) as u8, g.clamp(0, 255) as u8, b.clamp(0, 255) as u8]
}

/// Converts one decoded frame to tightly packed RGBA, nearest-neighbour
/// downscaled so neither side exceeds `max_side`. Returns `None` for
/// chroma layouts this converter does not handle (4:2:2).
pub fn yuv_to_rgba_scaled(frame: &Frame, max_side: u32) -> Option<(u32, u32, Vec<u8>)> {
    yuv_planes_to_rgba(
        frame.width,
        frame.height,
        frame.bit_depth,
        frame.chroma_format_idc,
        &frame.y,
        &frame.u,
        &frame.v,
        max_side,
    )
}

/// Output dimensions for a `width`x`height` source whose longest side is
/// capped at `max_side`, preserving aspect ratio with round-half-up.
fn scaled_dims(width: u32, height: u32, max_side: u32) -> (u32, u32) {
    let longest = width.max(height);
    if max_side == 0 || longest <= max_side {
        return (width.max(1), height.max(1));
    }
    let m = u64::from(max_side);
    let l = u64::from(longest);
    let fit = |side: u32| -> u32 {
        let n = u64::from(side) * m;
        ((n + l / 2) / l).max(1) as u32
    };
    (fit(width), fit(height))
}

/// Plane-level converter behind [`yuv_to_rgba_scaled`]; kept separate so the
/// colour conversion is testable without a decoded [`Frame`] (non-exhaustive).
#[allow(clippy::too_many_arguments)]
pub fn yuv_planes_to_rgba(
    width: u32,
    height: u32,
    bit_depth: u8,
    chroma_format_idc: u32,
    y_plane: &PixelData,
    u_plane: &PixelData,
    v_plane: &PixelData,
    max_side: u32,
) -> Option<(u32, u32, Vec<u8>)> {
    let sw = width as usize;
    let sh = height as usize;
    if sw == 0 || sh == 0 {
        return None;
    }
    let chroma = chroma_format_idc;
    if chroma != 0 && chroma != 1 && chroma != 3 {
        return None;
    }
    let (cw_shift, ch_shift) = match chroma {
        1 => (1usize, 1usize),
        0 => (0usize, 0usize),
        _ => (0usize, 0usize),
    };
    let cw = sw >> cw_shift;
    let ch = sh >> ch_shift;
    let shift = plane_shift(bit_depth);

    // Keep aspect ratio; integer arithmetic so the published size is exact.
    let (dw, dh) = scaled_dims(width, height, max_side);
    let dw_us = dw as usize;
    let dh_us = dh as usize;
    let mut out = vec![0u8; dw_us * dh_us * 4];
    let mut xmap = vec![0usize; dw_us];
    for (dx, slot) in xmap.iter_mut().enumerate() {
        *slot = (dx * sw / dw_us).min(sw - 1);
    }
    for dy in 0..dh_us {
        let sy = (dy * sh / dh_us).min(sh - 1);
        let row = dy * dw_us * 4;
        let cy = if chroma == 0 { sy } else { (sy >> ch_shift).min(ch.saturating_sub(1)) };
        for (dx, &sx) in xmap.iter().enumerate() {
            let y = (sample(y_plane, sx, sy, sw) >> shift).clamp(0, 255);
            let (cb, cr) = if chroma == 0 {
                (128, 128)
            } else {
                let cx = (sx >> cw_shift).min(cw.saturating_sub(1));
                (
                    (sample(u_plane, cx, cy, cw) >> shift).clamp(0, 255),
                    (sample(v_plane, cx, cy, cw) >> shift).clamp(0, 255),
                )
            };
            let [r, g, b] = yuv_to_rgb(y, cb, cr);
            let o = row + dx * 4;
            out[o] = r;
            out[o + 1] = g;
            out[o + 2] = b;
            out[o + 3] = 255;
        }
    }
    Some((dw, dh, out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn convert_8bit(
        width: u32,
        height: u32,
        y: Vec<u8>,
        u: Vec<u8>,
        v: Vec<u8>,
        chroma: u32,
        max_side: u32,
    ) -> Option<(u32, u32, Vec<u8>)> {
        yuv_planes_to_rgba(
            width,
            height,
            8,
            chroma,
            &PixelData::U8(y),
            &PixelData::U8(u),
            &PixelData::U8(v),
            max_side,
        )
    }

    #[test]
    fn yuv_to_rgb_matches_bt709_limited_anchors() {
        assert_eq!(yuv_to_rgb(16, 128, 128), [0, 0, 0]);
        assert_eq!(yuv_to_rgb(235, 128, 128), [255, 255, 255]);
        // Pure red in limited-range BT.709: Y=63, Cb=102, Cr=240.
        // Integer BT.709 coefficients give R=256->255, G=1, B=0.
        assert_eq!(yuv_to_rgb(63, 102, 240), [255, 1, 0]);
    }

    #[test]
    fn downscale_fits_max_side_and_packs_rgba() {
        // 8x4 frame entirely black in YUV but with opaque alpha.
        let (w, h, rgba) =
            convert_8bit(8, 4, vec![16u8; 32], vec![128u8; 8], vec![128u8; 8], 1, 4).unwrap();
        assert_eq!((w, h), (4, 2));
        assert_eq!(rgba.len(), 4 * 2 * 4);
        assert!(rgba.as_chunks::<4>().0.iter().all(|p| *p == [0, 0, 0, 255]));
    }

    #[test]
    fn no_downscale_keeps_native_size_for_small_frames() {
        // 2x2: luma white, chroma neutral -> every pixel white.
        let (w, h, rgba) =
            convert_8bit(2, 2, vec![235; 4], vec![128; 1], vec![128; 1], 1, 1024).unwrap();
        assert_eq!((w, h), (2, 2));
        assert!(rgba.as_chunks::<4>().0.iter().all(|p| *p == [255, 255, 255, 255]));
    }

    #[test]
    fn sixteen_bit_samples_are_reduced_to_eight_bit() {
        // 10-bit: black=64, white=940 -> shifted by 2 gives 16 and 235 anchors.
        let (_, _, rgba) = yuv_planes_to_rgba(
            2,
            2,
            10,
            1,
            &PixelData::U16(vec![940; 4]),
            &PixelData::U16(vec![512; 1]),
            &PixelData::U16(vec![512; 1]),
            1024,
        )
        .unwrap();
        assert_eq!(&rgba[..4], &[255, 255, 255, 255]);
    }

    #[test]
    fn monochrome_chroma_is_neutral() {
        let (_, _, rgba) =
            convert_8bit(2, 2, vec![235; 4], Vec::new(), Vec::new(), 0, 1024).unwrap();
        assert_eq!(&rgba[..4], &[255, 255, 255, 255]);
    }

    #[test]
    fn four_two_two_is_rejected() {
        assert!(convert_8bit(2, 2, vec![16; 4], vec![128; 2], vec![128; 2], 2, 1024).is_none());
    }

    #[test]
    fn scaled_dims_cap_longest_side_at_720p() {
        // Native iPhone 15 Pro portrait -> 720-width-class portrait at 1280 tall.
        assert_eq!(scaled_dims(1179, 2556, MAX_OUTPUT_SIDE), (590, 1280));
        // Landscape 1920x1080 -> exact 1280x720.
        assert_eq!(scaled_dims(1920, 1080, MAX_OUTPUT_SIDE), (1280, 720));
        // Smaller frames pass through untouched.
        assert_eq!(scaled_dims(640, 360, MAX_OUTPUT_SIDE), (640, 360));
        // Degenerate inputs never produce a zero dimension.
        assert_eq!(scaled_dims(0, 100, MAX_OUTPUT_SIDE), (1, 100));
    }
}
