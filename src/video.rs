use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Coarse RGB grid used by the frame-still idle timer. The top rows cover the
/// iPhone status bar / Dynamic Island (clock, battery); those system chrome
/// ticks must not count as screen activity or the stream would never time out.
const ACTIVITY_GRID_COLS: usize = 32;
const ACTIVITY_GRID_ROWS: usize = 64;
const ACTIVITY_STATUS_BAR_ROWS: usize = 5;
const ACTIVITY_SAMPLES: usize = 4;
const ACTIVITY_CELL_DELTA: u8 = 12;

/// Latest decoded screen frame and the display metadata needed to orient it.
///
/// The media actor owns the producer side (software HEVC decoder thread); the
/// UI thread takes a cheap `Arc` snapshot on each timer tick and only uploads
/// a new texture when `generation` advances.
#[derive(Clone)]
pub struct VideoBus {
    inner: Arc<Mutex<BusState>>,
    generation: Arc<AtomicU64>,
    /// Advances only when a published frame's grid averages change outside the
    /// status-bar band. Duplicate frames and a ticking clock are still screen.
    activity_generation: Arc<AtomicU64>,
}

struct BusState {
    frame: Option<VideoFrame>,
    display: Option<DisplayGeometry>,
    activity: Option<FrameActivity>,
    /// Monotonic stream token. Every start/clear advances it so a decoder
    /// worker from a stopped stream cannot publish into a newer one, and a
    /// late clear from an old handle cannot wipe a newer stream.
    stream: u64,
}

#[derive(Clone, PartialEq, Eq)]
struct FrameActivity {
    width: u32,
    height: u32,
    cells: Vec<[u8; 3]>,
}

impl FrameActivity {
    /// Averages a small sample per grid cell so codec noise cannot flip the
    /// still-screen signal while real content changes (typing, taps, scrolling,
    /// video) alter cell averages well past the per-channel threshold.
    fn sample(width: u32, height: u32, rgba: &[u8]) -> Self {
        let w = width as usize;
        let h = height as usize;
        let rows = ACTIVITY_GRID_ROWS - ACTIVITY_STATUS_BAR_ROWS;
        let mut cells = Vec::with_capacity(rows * ACTIVITY_GRID_COLS);
        for row in ACTIVITY_STATUS_BAR_ROWS..ACTIVITY_GRID_ROWS {
            let y0 = row * h / ACTIVITY_GRID_ROWS;
            let y1 = ((row + 1) * h / ACTIVITY_GRID_ROWS).max(y0 + 1).min(h);
            for col in 0..ACTIVITY_GRID_COLS {
                let x0 = col * w / ACTIVITY_GRID_COLS;
                let x1 = ((col + 1) * w / ACTIVITY_GRID_COLS).max(x0 + 1).min(w);
                let mut sums = [0u32; 3];
                for sy in 0..ACTIVITY_SAMPLES {
                    let y = (y0 + (y1 - y0) * (2 * sy + 1) / (2 * ACTIVITY_SAMPLES)).min(h - 1);
                    for sx in 0..ACTIVITY_SAMPLES {
                        let x =
                            (x0 + (x1 - x0) * (2 * sx + 1) / (2 * ACTIVITY_SAMPLES)).min(w - 1);
                        let i = (y * w + x) * 4;
                        sums[0] += u32::from(rgba[i]);
                        sums[1] += u32::from(rgba[i + 1]);
                        sums[2] += u32::from(rgba[i + 2]);
                    }
                }
                let n = (ACTIVITY_SAMPLES * ACTIVITY_SAMPLES) as u32;
                cells.push([
                    (sums[0] / n) as u8,
                    (sums[1] / n) as u8,
                    (sums[2] / n) as u8,
                ]);
            }
        }
        Self {
            width,
            height,
            cells,
        }
    }

    fn differs(&self, other: &Self) -> bool {
        if self.width != other.width || self.height != other.height {
            return true;
        }
        self.cells.iter().zip(&other.cells).any(|(a, b)| {
            a[0].abs_diff(b[0]) > ACTIVITY_CELL_DELTA
                || a[1].abs_diff(b[1]) > ACTIVITY_CELL_DELTA
                || a[2].abs_diff(b[2]) > ACTIVITY_CELL_DELTA
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayGeometry {
    pub width: u32,
    pub height: u32,
    pub rotation: i32,
}

#[derive(Clone)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Arc<Vec<u8>>,
    pub generation: u64,
}

#[derive(Clone)]
pub struct VideoSnapshot {
    pub frame: Option<VideoFrame>,
    pub display: Option<DisplayGeometry>,
}

impl Default for VideoBus {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoBus {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(BusState {
                frame: None,
                display: None,
                activity: None,
                stream: 0,
            })),
            generation: Arc::new(AtomicU64::new(0)),
            activity_generation: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Starts a new display stream and returns its token. Any frame published
    /// with an older token is rejected, and the previous frame is cleared in
    /// the same critical section that installs the new geometry.
    pub fn start_stream(&self, width: u32, height: u32, rotation: i32) -> u64 {
        if let Ok(mut state) = self.inner.lock() {
            state.stream = state.stream.wrapping_add(1);
            let token = state.stream;
            state.display = Some(DisplayGeometry {
                width,
                height,
                rotation,
            });
            state.frame = None;
            state.activity = None;
            self.generation.fetch_add(1, Ordering::Release);
            return token;
        }
        0
    }

    /// Rotation belongs to one stream token; a late poll from a stopped
    /// stream cannot rotate a newer display.
    pub fn set_rotation(&self, stream: u64, rotation: i32) {
        if let Ok(mut state) = self.inner.lock() {
            if state.stream != stream {
                return;
            }
            if let Some(display) = state.display.as_mut() {
                if display.rotation != rotation {
                    display.rotation = rotation;
                    self.generation.fetch_add(1, Ordering::Release);
                }
            }
        }
    }

    pub fn publish_frame(&self, stream: u64, width: u32, height: u32, rgba: Vec<u8>) {
        if width == 0 || height == 0 || rgba.len() != width as usize * height as usize * 4 {
            return;
        }
        let activity = FrameActivity::sample(width, height, &rgba);
        if let Ok(mut state) = self.inner.lock() {
            if state.stream != stream {
                return;
            }
            let changed = state
                .activity
                .as_ref()
                .is_none_or(|previous| previous.differs(&activity));
            state.activity = Some(activity);
            let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
            state.frame = Some(VideoFrame {
                width,
                height,
                rgba: Arc::new(rgba),
                generation,
            });
            if changed {
                self.activity_generation.fetch_add(1, Ordering::Release);
            }
        }
    }

    #[cfg(test)]
    pub fn snapshot(&self) -> VideoSnapshot {
        self.snapshot_with_generation().0
    }

    /// Snapshot paired with the bus generation observed under the same lock.
    /// Every generation bump happens while `inner` is held, so a painter that
    /// records this value will repaint on the next tick if a frame lands while
    /// it is still drawing.
    pub fn snapshot_with_generation(&self) -> (VideoSnapshot, u64) {
        match self.inner.lock() {
            Ok(state) => (
                VideoSnapshot {
                    frame: state.frame.clone(),
                    display: state.display,
                },
                self.generation.load(Ordering::Acquire),
            ),
            Err(_) => (
                VideoSnapshot {
                    frame: None,
                    display: None,
                },
                self.generation.load(Ordering::Acquire),
            ),
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Counter for the frame-still idle timer: advances on the first frame of
    /// a stream and whenever the screen content outside the status bar changes.
    pub fn activity_generation(&self) -> u64 {
        self.activity_generation.load(Ordering::Acquire)
    }

    /// Clears the frame and geometry only if `stream` is still current, then
    /// advances the token so any late worker publish is rejected.
    pub fn clear_stream(&self, stream: u64) {
        if let Ok(mut state) = self.inner.lock() {
            if state.stream != stream {
                return;
            }
            state.stream = state.stream.wrapping_add(1);
            state.frame = None;
            state.display = None;
            state.activity = None;
            self.generation.fetch_add(1, Ordering::Release);
        }
    }

}

/// Output canvas size of a decoded frame after the display's rotation is
/// applied, mirroring `contentSize` + `drawFrame` in the original viewer.
pub fn oriented_size(
    frame_w: u32,
    frame_h: u32,
    display: Option<DisplayGeometry>,
) -> (u32, u32) {
    let (fw, fh) = match display {
        Some(d) if d.width > 0 => {
            let scale = (frame_w as f32 / d.width as f32).min(1.0);
            (
                frame_w.min((d.width as f32 * scale).round() as u32),
                frame_h.min((d.height as f32 * scale).round() as u32),
            )
        }
        _ => (frame_w, frame_h),
    };
    let sideways = visual_rotation(frame_w, frame_h, display).rem_euclid(180) == 90;
    if sideways {
        (fh.max(1), fw.max(1))
    } else {
        (fw.max(1), fh.max(1))
    }
}

/// Rotation applied to display frames: only when the decoded frame and the
/// native display orientation agree. Port of `applyDisplayRotation`.
pub fn visual_rotation(frame_w: u32, frame_h: u32, display: Option<DisplayGeometry>) -> i32 {
    let Some(d) = display else { return 0 };
    let frame_landscape = frame_w > frame_h;
    let native_landscape = d.width > d.height;
    if frame_landscape == native_landscape {
        d.rotation
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_roundtrips_frame_and_rotation_bumps_generation() {
        let bus = VideoBus::new();
        let stream = bus.start_stream(1179, 2556, 0);
        let before = bus.generation();
        bus.publish_frame(stream, 2, 1, vec![255; 8]);
        let snap = bus.snapshot();
        let frame = snap.frame.expect("frame");
        assert_eq!((frame.width, frame.height), (2, 1));
        assert!(frame.generation > before);
        bus.set_rotation(stream, -90);
        assert_eq!(bus.snapshot().display.unwrap().rotation, -90);
        assert!(bus.generation() > frame.generation);
        // Frame-still detection must ignore display/rotation/clear updates.
        let activity = bus.activity_generation();
        assert_eq!(activity, 1);
        let next = bus.start_stream(1179, 2556, 0);
        bus.set_rotation(next, 0);
        assert_eq!(bus.activity_generation(), activity);
        bus.publish_frame(next, 2, 1, vec![128; 8]);
        assert_eq!(bus.activity_generation(), activity + 1);
        bus.clear_stream(next);
        assert_eq!(bus.activity_generation(), activity + 1);
        let cleared = bus.snapshot();
        assert!(cleared.frame.is_none());
        assert!(cleared.display.is_none());
    }

    #[test]
    fn activity_generation_ignores_duplicates_and_status_bar_ticks() {
        let bus = VideoBus::new();
        let (w, h) = (320u32, 640u32);
        let stream = bus.start_stream(w, h, 0);
        let mut rgba = vec![0u8; w as usize * h as usize * 4];
        bus.publish_frame(stream, w, h, rgba.clone());
        let base = bus.activity_generation();
        assert_eq!(base, 1);

        // A duplicate frame refreshes the UI frame but is still screen.
        let before = bus.generation();
        bus.publish_frame(stream, w, h, rgba.clone());
        assert!(bus.generation() > before);
        assert_eq!(bus.activity_generation(), base);

        // A clock/battery change inside the top 5/64 rows (y < 50) is ignored.
        for y in 4..40 {
            for x in 20..60 {
                let i = ((y * w as usize) + x) * 4;
                rgba[i] = 255;
                rgba[i + 1] = 255;
                rgba[i + 2] = 255;
            }
        }
        bus.publish_frame(stream, w, h, rgba.clone());
        assert_eq!(bus.activity_generation(), base);

        // A content change below the status bar counts as fresh activity.
        for y in 400..440 {
            for x in 100..140 {
                let i = ((y * w as usize) + x) * 4;
                rgba[i] = 255;
                rgba[i + 1] = 255;
                rgba[i + 2] = 255;
            }
        }
        bus.publish_frame(stream, w, h, rgba);
        assert_eq!(bus.activity_generation(), base + 1);

        // A new stream starts with a fresh baseline frame.
        let next = bus.start_stream(w, h, 0);
        bus.publish_frame(next, w, h, vec![0; w as usize * h as usize * 4]);
        assert_eq!(bus.activity_generation(), base + 2);
    }

    #[test]
    fn ignores_malformed_frames() {
        let bus = VideoBus::new();
        let stream = bus.start_stream(100, 100, 0);
        bus.publish_frame(stream, 2, 2, vec![0; 3]);
        assert!(bus.snapshot().frame.is_none());
    }

    #[test]
    fn stale_decoder_publish_after_stop_or_restart_is_dropped() {
        let bus = VideoBus::new();
        let first = bus.start_stream(100, 100, 0);
        bus.publish_frame(first, 1, 1, vec![1; 4]);
        assert!(bus.snapshot().frame.is_some());

        bus.clear_stream(first);
        // A worker that already passed its alive check cannot repaint after
        // teardown cleared the bus.
        bus.publish_frame(first, 1, 1, vec![2; 4]);
        assert!(bus.snapshot().frame.is_none());

        let second = bus.start_stream(100, 100, 0);
        // Late publish from the old worker must not overwrite the new stream.
        bus.publish_frame(first, 1, 1, vec![3; 4]);
        assert!(bus.snapshot().frame.is_none());
        bus.publish_frame(second, 1, 1, vec![4; 4]);
        let frame = bus.snapshot().frame.expect("new stream frame");
        assert_eq!(frame.rgba.as_slice(), &[4; 4]);

        // A late clear from the old handle must not wipe the new stream.
        bus.clear_stream(first);
        assert!(bus.snapshot().frame.is_some());
        assert!(bus.snapshot().display.is_some());

        // The old rotation poll must not rotate the new stream either.
        bus.set_rotation(first, 90);
        assert_eq!(bus.snapshot().display.unwrap().rotation, 0);
        bus.set_rotation(second, 90);
        assert_eq!(bus.snapshot().display.unwrap().rotation, 90);
    }

    #[test]
    fn orientation_matches_viewer_rules() {
        let portrait = Some(DisplayGeometry { width: 1179, height: 2556, rotation: 0 });
        assert_eq!(oriented_size(1024, 768, portrait), (1024, 768));
        assert_eq!(visual_rotation(1024, 768, portrait), 0);

        let rotated = Some(DisplayGeometry { width: 1179, height: 2556, rotation: 90 });
        // Portrait frame rotated by the display rotation -> sideways canvas.
        assert_eq!(oriented_size(588, 1024, rotated), (1024, 588));
        assert_eq!(visual_rotation(588, 1024, rotated), 90);
        // Landscape frame from a rotated device is already upright.
        assert_eq!(visual_rotation(1024, 588, rotated), 0);
        assert_eq!(oriented_size(1024, 588, rotated), (1024, 588));

        // Frame wider than display is clamped to the display width; height
        // stays capped at the frame height (reference `contentSize`).
        let wide = Some(DisplayGeometry { width: 500, height: 1000, rotation: 0 });
        assert_eq!(oriented_size(1000, 800, wide), (500, 800));
    }
}
