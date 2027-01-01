use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Latest decoded screen frame and the display metadata needed to orient it.
///
/// The media actor owns the producer side (software HEVC decoder thread); the
/// UI thread takes a cheap `Arc` snapshot on each timer tick and only uploads
/// a new texture when `generation` advances.
#[derive(Clone)]
pub struct VideoBus {
    inner: Arc<Mutex<BusState>>,
    generation: Arc<AtomicU64>,
    /// Advances only when a decoded frame is published. Display, rotation and
    /// clear updates bump `generation` for the texture cache but must not be
    /// mistaken for fresh video by the frame-still idle timer.
    frame_generation: Arc<AtomicU64>,
}

struct BusState {
    frame: Option<VideoFrame>,
    display: Option<DisplayGeometry>,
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
            })),
            generation: Arc::new(AtomicU64::new(0)),
            frame_generation: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn set_display(&self, width: u32, height: u32, rotation: i32) {
        if let Ok(mut state) = self.inner.lock() {
            state.display = Some(DisplayGeometry {
                width,
                height,
                rotation,
            });
            state.frame = None;
        }
        self.generation.fetch_add(1, Ordering::Release);
    }

    pub fn set_rotation(&self, rotation: i32) {
        let mut changed = false;
        if let Ok(mut state) = self.inner.lock() {
            if let Some(display) = state.display.as_mut() {
                if display.rotation != rotation {
                    display.rotation = rotation;
                    changed = true;
                }
            }
        }
        if changed {
            self.generation.fetch_add(1, Ordering::Release);
        }
    }

    pub fn publish_frame(&self, width: u32, height: u32, rgba: Vec<u8>) {
        if width == 0 || height == 0 || rgba.len() != width as usize * height as usize * 4 {
            return;
        }
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        if let Ok(mut state) = self.inner.lock() {
            state.frame = Some(VideoFrame {
                width,
                height,
                rgba: Arc::new(rgba),
                generation,
            });
        }
        self.frame_generation.fetch_add(1, Ordering::Release);
    }

    pub fn snapshot(&self) -> VideoSnapshot {
        match self.inner.lock() {
            Ok(state) => VideoSnapshot {
                frame: state.frame.clone(),
                display: state.display,
            },
            Err(_) => VideoSnapshot {
                frame: None,
                display: None,
            },
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Counter that advances only when a decoded frame is published.
    pub fn frame_generation(&self) -> u64 {
        self.frame_generation.load(Ordering::Acquire)
    }

    /// Clears the frame and display geometry when a stream stops so a later
    /// session never paints a stale screen.
    pub fn clear(&self) {
        if let Ok(mut state) = self.inner.lock() {
            state.frame = None;
            state.display = None;
        }
        self.generation.fetch_add(1, Ordering::Release);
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
        bus.set_display(1179, 2556, 0);
        let before = bus.generation();
        bus.publish_frame(2, 1, vec![255; 8]);
        let snap = bus.snapshot();
        let frame = snap.frame.expect("frame");
        assert_eq!((frame.width, frame.height), (2, 1));
        assert!(frame.generation > before);
        bus.set_rotation(-90);
        assert_eq!(bus.snapshot().display.unwrap().rotation, -90);
        assert!(bus.generation() > frame.generation);
        // Frame-still detection must ignore display/rotation/clear updates.
        let frame_gen = bus.frame_generation();
        assert_eq!(frame_gen, 1);
        bus.set_display(1179, 2556, 0);
        bus.set_rotation(0);
        assert_eq!(bus.frame_generation(), frame_gen);
        bus.publish_frame(2, 1, vec![128; 8]);
        assert_eq!(bus.frame_generation(), frame_gen + 1);
        bus.clear();
        assert_eq!(bus.frame_generation(), frame_gen + 1);
        let cleared = bus.snapshot();
        assert!(cleared.frame.is_none());
        assert!(cleared.display.is_none());
    }

    #[test]
    fn ignores_malformed_frames() {
        let bus = VideoBus::new();
        bus.publish_frame(2, 2, vec![0; 3]);
        assert!(bus.snapshot().frame.is_none());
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
