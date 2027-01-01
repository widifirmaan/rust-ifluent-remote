//! Pure-Rust renderer for the floating Liquid Glass shell. Layout follows the
//! original CSS: a fixed design frame (1280x1920 portrait / 2480x1920
//! landscape) scaled uniformly into the window, painted into a premultiplied
//! RGBA `tiny-skia` pixmap that the layered Win32 window uploads directly.

use std::time::Instant;

use tiny_skia::{Color, LineCap, LineJoin, Pixmap, PixmapPaint, Stroke, Transform};

use super::paint::{self, rect_ltrb, Ctx};
use super::state::{FocusField, OverlayAction, UiState};
use super::text::{Align, TextEngine, TextSpec};
use crate::specs::{self, DeviceSpec, DESIGN_PX_PER_INCH};
use crate::video::{oriented_size, visual_rotation, VideoFrame, VideoSnapshot};

/// Bounding box `(x, y, w, h)` inside the design frame where the device stage
/// is centered. The stage keeps the attached device's physical proportions.
pub(super) const AREA_PORTRAIT: (f32, f32, f32, f32) = (192.0, 108.0, 786.0, 1704.0);
pub(super) const AREA_LANDSCAPE: (f32, f32, f32, f32) = (80.0, 140.0, 2160.0, 1640.0);

pub(super) const BLUE: [u8; 4] = [0, 122, 255, 255];
pub(super) const INK: [u8; 4] = [17, 17, 20, 255];
pub(super) const INK2: [u8; 4] = [60, 60, 70, 255];
pub(super) const WHITE: [u8; 4] = [255, 255, 255, 255];
pub(super) const LABEL: [u8; 4] = [255, 255, 255, 245];
pub(super) const LABEL2: [u8; 4] = [255, 255, 255, 173];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorKind {
    Arrow,
    Hand,
    IBeam,
    SizeNS,
    SizeWE,
    SizeNWSE,
    SizeNESW,
    SizeAll,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResizeDir {
    N,
    S,
    E,
    W,
    NE,
    NW,
    SE,
    SW,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsRowKind {
    Repair,
    Tailscale,
    Cred,
    IdleTimeout,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HitAction {
    Block,
    Stage,
    Overlay,
    RailButton(String),
    Unlock,
    SettingsToggle,
    SettingsRow(SettingsRowKind),
    SettingsClose,
    Minimize,
    Close,
    WizardClose,
    DragWindow,
    UsbDevice(usize),
    Pair,
    CancelPair,
    CheckDevice,
    ToTailscale,
    RepairAgain,
    TsDevice(usize),
    ToCreds,
    BackStep2,
    BackStep3,
    Focus(FocusField),
    Finish,
    ClipCancel,
    CableUsb,
    CableRepair,
    ConfirmYes,
    ConfirmNo,
    Resize(ResizeDir),
}

#[derive(Clone, Debug)]
pub struct Hit {
    /// `[x, y, w, h]` in window pixels.
    pub rect: [f32; 4],
    pub action: HitAction,
    pub cursor: CursorKind,
}

impl Hit {
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.rect[0] && y >= self.rect[1] && x < self.rect[0] + self.rect[2] && y < self.rect[1] + self.rect[3]
    }
}

#[derive(Clone, Debug)]
pub struct RenderOutput {
    pub hits: Vec<Hit>,
    /// Stage rectangle `[x, y, w, h]` in window pixels.
    pub stage: [f32; 4],
    pub vr: i32,
    pub wizard_scroll_max: f32,
    pub animating: bool,
    pub cursor: CursorKind,
}

#[derive(Clone, Copy)]
pub(super) struct Geo {
    pub ctx: Ctx,
    pub stage_x: f32,
    pub stage_y: f32,
    pub stage_w: f32,
    pub stage_h: f32,
    pub radius: f32,
}

/// Integer stage rectangle in window pixels. Every stage layer (video,
/// wizard, cable modal, settings, confirm) uploads into a pixmap of exactly
/// this size and origin, so the rounded mask, stroke and hit rect agree to
/// the pixel instead of clipping fractional edges into black bars.
#[derive(Clone, Copy, Debug)]
pub(super) struct StagePx {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

impl StagePx {
    pub fn rect(&self) -> tiny_skia::Rect {
        rect_ltrb(
            self.x as f32,
            self.y as f32,
            (self.x + self.w as i32) as f32,
            (self.y + self.h as i32) as f32,
        )
    }

    pub fn hit(&self) -> [f32; 4] {
        [self.x as f32, self.y as f32, self.w as f32, self.h as f32]
    }

    pub fn origin(&self) -> (f32, f32) {
        (self.x as f32, self.y as f32)
    }
}

impl Geo {
    pub(super) fn stage_px(&self) -> StagePx {
        let l = self.ctx.x(self.stage_x).round() as i32;
        let t = self.ctx.y(self.stage_y).round() as i32;
        let r = (self.ctx.x(self.stage_x) + self.ctx.l(self.stage_w)).round() as i32;
        let b = (self.ctx.y(self.stage_y) + self.ctx.l(self.stage_h)).round() as i32;
        StagePx {
            x: l,
            y: t,
            w: (r - l).max(1) as u32,
            h: (b - t).max(1) as u32,
        }
    }

    /// Corner radius in stage pixels, derived from the device's corner ratio
    /// and clipped by the actual rounded stage size.
    pub(super) fn stage_radius(&self, px: &StagePx) -> f32 {
        let short = self.stage_w.min(self.stage_h).max(1.0);
        (self.radius / short) * px.w.min(px.h) as f32
    }
}

/// Stage rectangle for the attached device. The diagonal in inches sets the
/// physical scale (design pixels per inch), the live frame aspect sets the
/// shape when a stream is running, and the device's own corner radius is
/// applied as a fraction of the short side.
pub(super) fn geometry(vw: u32, vh: u32, spec: &DeviceSpec, frame_aspect: Option<f32>) -> Geo {
    let vwf = vw.max(1) as f32;
    let vhf = vh.max(1) as f32;
    let landscape = vwf > vhf;
    let (fw, fh) = if landscape { (2480.0, 1920.0) } else { (1280.0, 1920.0) };
    let s = (vwf / fw).min(vhf / fh);
    let tx = (vwf - fw * s) / 2.0;
    let ty = (vhf - fh * s) / 2.0;
    let (ax, ay, aw, ah) = if landscape { AREA_LANDSCAPE } else { AREA_PORTRAIT };
    let natural = if landscape { 1.0 / spec.aspect() } else { spec.aspect() };
    let aspect = frame_aspect.unwrap_or(natural).clamp(0.2, 5.0);
    let theta = (1.0 / aspect).atan();
    let diagonal = spec.inches.max(1.0) * DESIGN_PX_PER_INCH;
    let mut w = diagonal * theta.cos();
    let mut h = diagonal * theta.sin();
    let fit = (aw / w).min(ah / h).min(1.0);
    w *= fit;
    h *= fit;
    let sx = ax + (aw - w) / 2.0;
    let sy = ay + (ah - h) / 2.0;
    Geo {
        ctx: Ctx { s, tx, ty },
        stage_x: sx,
        stage_y: sy,
        stage_w: w,
        stage_h: h,
        radius: spec.corner_ratio() * w.min(h),
    }
}

struct VideoCache {
    gen: u64,
    w: u32,
    h: u32,
    vr: i32,
    pixmap: Pixmap,
}

pub struct Renderer {
    pub(super) text: TextEngine,
    pub(super) hover: Option<(f32, f32)>,
    pub(super) started: Instant,
    pub(super) wiz_open_prev: bool,
    pub(super) wiz_start: Instant,
    pub(super) pane_step_prev: u8,
    pub(super) pane_start: Instant,
    pub(super) cable_open_prev: bool,
    pub(super) cable_start: Instant,
    pub(super) confirm_open_prev: bool,
    pub(super) confirm_start: Instant,
    pub(super) settings_open_prev: bool,
    pub(super) settings_start: Instant,
    pub(super) clip_visible_prev: bool,
    pub(super) clip_start: Instant,
    pub(super) clip_pct: f32,
    pub(super) clip_pct_from: f32,
    pub(super) clip_pct_to: f32,
    pub(super) clip_pct_start: Instant,
    video_cache: Option<VideoCache>,
}

impl Default for Renderer {
    fn default() -> Self {
        Self::new()
    }
}

impl Renderer {
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            text: TextEngine::new(),
            hover: None,
            started: now,
            wiz_open_prev: false,
            wiz_start: now,
            pane_step_prev: 0,
            pane_start: now,
            cable_open_prev: false,
            cable_start: now,
            confirm_open_prev: false,
            confirm_start: now,
            settings_open_prev: false,
            settings_start: now,
            clip_visible_prev: false,
            clip_start: now,
            clip_pct: 0.0,
            clip_pct_from: 0.0,
            clip_pct_to: 0.0,
            clip_pct_start: now,
            video_cache: None,
        }
    }

    /// Topmost cursor for a window-pixel position, using the last frame's hits.
    pub fn cursor_at(&self, out: &RenderOutput, x: f32, y: f32) -> CursorKind {
        for hit in out.hits.iter().rev() {
            if hit.contains(x, y) {
                return hit.cursor;
            }
        }
        out.cursor
    }

    pub fn render(
        &mut self,
        pixmap: &mut Pixmap,
        state: &mut UiState,
        snapshot: &VideoSnapshot,
        now: Instant,
        mouse: Option<(f32, f32)>,
        maximized: bool,
    ) -> RenderOutput {
        self.hover = mouse;
        let (vw, vh) = (pixmap.width(), pixmap.height());

        // Video geometry: canvas target mirrors drawFrame in the viewer.
        let mut target_w = 0u32;
        let mut target_h = 0u32;
        let mut vr = 0i32;
        if let Some(frame) = &snapshot.frame {
            vr = visual_rotation(frame.width, frame.height, snapshot.display);
            (target_w, target_h) = oriented_size(frame.width, frame.height, snapshot.display);
        }
        let frame_aspect = (target_w > 0 && target_h > 0).then(|| target_w as f32 / target_h as f32);
        let spec = specs::for_product(&state.settings.product_type);
        let geo = geometry(vw, vh, &spec, frame_aspect);

        // Entry-animation bookkeeping.
        if state.wizard_open && !self.wiz_open_prev {
            self.wiz_start = now;
        }
        self.wiz_open_prev = state.wizard_open;
        if state.wizard_open && state.wizard_step != self.pane_step_prev {
            self.pane_start = now;
            self.pane_step_prev = state.wizard_step;
        }
        if state.cable_modal_open && !self.cable_open_prev {
            self.cable_start = now;
        }
        self.cable_open_prev = state.cable_modal_open;
        if state.confirm_open && !self.confirm_open_prev {
            self.confirm_start = now;
        }
        self.confirm_open_prev = state.confirm_open;
        if state.settings_open && !self.settings_open_prev {
            self.settings_start = now;
        }
        self.settings_open_prev = state.settings_open;
        if state.clip.visible && !self.clip_visible_prev {
            self.clip_start = now;
        }
        self.clip_visible_prev = state.clip.visible;
        let target_pct = if state.clip.visible { state.clip.pct as f32 } else { 0.0 };
        if (target_pct - self.clip_pct_to).abs() > 0.05 {
            self.clip_pct_from = self.clip_pct;
            self.clip_pct_to = target_pct;
            self.clip_pct_start = now;
        }
        let ct = (now.saturating_duration_since(self.clip_pct_start).as_secs_f32() / 0.25).clamp(0.0, 1.0);
        self.clip_pct = self.clip_pct_from + (self.clip_pct_to - self.clip_pct_from) * paint::ease_out(ct);
        let clip_moving = ct < 1.0;

        // No backdrop: the layered window stays transparent outside the
        // iPhone stage, rail, and transient overlays.
        pixmap.fill(Color::TRANSPARENT);
        let mut hits: Vec<Hit> = Vec::new();
        let mut scroll_max = 0.0f32;

        if !state.wizard_open {
            self.draw_main(pixmap, state, snapshot, &geo, now, target_w, target_h, vr, &mut hits);
        }
        if state.wizard_open {
            scroll_max = self.draw_wizard(pixmap, state, &geo, now, &mut hits);
        }
        let stage_bounds = geo.stage_px().hit();
        if state.cable_modal_open {
            let start = hits.len();
            self.draw_cable(pixmap, state, &geo, now, &mut hits);
            clip_hits_to_stage(&mut hits[start..], stage_bounds);
        }
        if state.confirm_open {
            let start = hits.len();
            self.draw_confirm(pixmap, state, &geo, now, &mut hits);
            clip_hits_to_stage(&mut hits[start..], stage_bounds);
        }
        if !maximized {
            push_resize_hits(vw as f32, vh as f32, &mut hits);
        }

        // Animating flag drives the shell's frame timer.
        let entry_running = (state.wizard_open
            && now.saturating_duration_since(self.wiz_start).as_secs_f32() < 0.31)
            || (state.cable_modal_open
                && now.saturating_duration_since(self.cable_start).as_secs_f32() < 0.33)
            || (state.confirm_open
                && now.saturating_duration_since(self.confirm_start).as_secs_f32() < 0.23)
            || (state.settings_open
                && now.saturating_duration_since(self.settings_start).as_secs_f32() < 0.31)
            || (state.clip.visible
                && now.saturating_duration_since(self.clip_start).as_secs_f32() < 0.29)
            || state.animating(now)
            || clip_moving;
        let cursor = mouse
            .map(|(x, y)| {
                hits.iter()
                    .rev()
                    .find(|h| h.contains(x, y))
                    .map(|h| h.cursor)
                    .unwrap_or(CursorKind::Arrow)
            })
            .unwrap_or(CursorKind::Arrow);

        let stage_px = geo.stage_px();
        RenderOutput {
            hits,
            stage: stage_px.hit(),
            vr,
            wizard_scroll_max: scroll_max,
            animating: entry_running,
            cursor,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_main(
        &mut self,
        pixmap: &mut Pixmap,
        state: &mut UiState,
        snapshot: &VideoSnapshot,
        geo: &Geo,
        now: Instant,
        target_w: u32,
        target_h: u32,
        vr: i32,
        hits: &mut Vec<Hit>,
    ) {
        let ctx = geo.ctx;
        let px = geo.stage_px();
        let stage_rect = px.rect();
        let radius_px = geo.stage_radius(&px);
        let origin = px.origin();
        let sw = px.w;
        let sh = px.h;

        let stage_hit_start = hits.len();
        // Stage hit first so stage-local controls pushed later win.
        hits.push(Hit {
            rect: px.hit(),
            action: HitAction::Stage,
            cursor: CursorKind::Arrow,
        });

        let mut stage_pix = Pixmap::new(sw, sh).unwrap_or_else(|| Pixmap::new(1, 1).unwrap());
        stage_pix.fill(paint::rgb(16, 17, 22));
        // Stage-local layer: coordinates are already relative to the stage
        // pixmap, so the stage origin must not be subtracted twice.
        let lctx = Ctx { s: ctx.s, tx: 0.0, ty: 0.0 };

        let view = state.overlay();
        if state.should_stream() {
            if let Some(frame) = &snapshot.frame {
                self.paint_video(&mut stage_pix, frame, target_w, target_h, vr);
            }
        }
        if !view.hidden {
            let action = state.overlay_action;
            self.draw_overlay(&mut stage_pix, lctx, origin, geo, &view, action, now, hits);
        }
        if state.settings_open {
            let full = rect_ltrb(0.0, 0.0, sw as f32, sh as f32);
            let p = paint::solid_paint(Color::from_rgba8(0, 0, 0, 92));
            stage_pix.fill_rect(full, &p, Transform::identity(), None);
            self.draw_settings(&mut stage_pix, lctx, origin, geo, state, now, hits);
        }
        if state.clip.visible {
            self.draw_clip(&mut stage_pix, lctx, origin, geo, state, now, hits);
        }
        if !state.cable_modal_open {
            self.draw_alerts(&mut stage_pix, lctx, geo, state, now);
        }

        if let Some(mask) = paint::rr_mask(sw, sh, 0.0, 0.0, sw as f32, sh as f32, radius_px) {
            stage_pix.apply_mask(&mask);
        }
        let paint = PixmapPaint::default();
        pixmap.draw_pixmap(px.x, px.y, stage_pix.as_ref(), &paint, Transform::identity(), None);
        paint::stroke_rr(pixmap, stage_rect, radius_px, Color::from_rgba8(255, 255, 255, 51), 1.5 * ctx.s);

        clip_hits_to_stage(&mut hits[stage_hit_start..], px.hit());
        self.draw_rail(pixmap, geo, state, hits, false);
    }

    fn paint_video(&mut self, stage_pix: &mut Pixmap, frame: &VideoFrame, target_w: u32, target_h: u32, vr: i32) {
        let (sw, sh) = (stage_pix.width(), stage_pix.height());
        let ok = matches!(
            &self.video_cache,
            Some(c) if c.gen == frame.generation && c.w == sw && c.h == sh && c.vr == vr
        );
        if !ok {
            let Some(mut cache_pix) = Pixmap::new(sw, sh) else {
                return;
            };
            render_video_into(&mut cache_pix, frame, target_w, target_h, vr);
            self.video_cache = Some(VideoCache {
                gen: frame.generation,
                w: sw,
                h: sh,
                vr,
                pixmap: cache_pix,
            });
        }
        if let Some(cache) = &self.video_cache {
            let paint = PixmapPaint::default();
            stage_pix.draw_pixmap(0, 0, cache.pixmap.as_ref(), &paint, Transform::identity(), None);
        }
    }

    pub(super) fn measure(&mut self, spec: &TextSpec) -> (f32, f32) {
        self.text.measure(spec)
    }

    pub(super) fn hovered(&self, r: tiny_skia::Rect) -> bool {
        match self.hover {
            Some((x, y)) => x >= r.left() && y >= r.top() && x < r.right() && y < r.bottom(),
            None => false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_overlay(
        &mut self,
        pix: &mut Pixmap,
        lctx: Ctx,
        origin: (f32, f32),
        geo: &Geo,
        view: &super::state::OverlayView,
        action: OverlayAction,
        now: Instant,
        hits: &mut Vec<Hit>,
    ) {
        let s = lctx.s;
        let sw_px = lctx.l(geo.stage_w);
        let sh_px = lctx.l(geo.stage_h);
        let stage_rect = rect_ltrb(0.0, 0.0, sw_px, sh_px);
        // Opaque dark radial gradient across the stage.
        paint::fill_rr_radial(
            pix,
            stage_rect,
            0.0,
            sw_px * 0.5,
            sh_px * 0.4,
            sw_px * 0.85,
            sh_px * 0.70,
            0.0,
            0.0,
            0.0,
            0.0,
            1.0,
            &[(0.0, [28, 29, 36, 235]), (1.0, [10, 11, 14, 250])],
        );

        let wrap_title = (geo.stage_w - 192.0) * s;
        let title_spec = TextSpec::single(view.title.clone(), 48.0 * s, 680, LABEL, 55.2 * s)
            .wrap(wrap_title)
            .align(Align::Center);
        let (_, title_h) = self.text.measure(&title_spec);
        let sub_spec = TextSpec::single(view.sub.clone(), 30.0 * s, 400, LABEL2, 43.5 * s)
            .wrap(520.0 * s)
            .align(Align::Center);
        let (_, sub_h) = self.text.measure(&sub_spec);

        let has_pill = !view.action_label.is_empty() && action != OverlayAction::None;
        let gap = 18.0 * s;
        let orb = 148.0 * s;
        let mut total = orb + 14.0 * s + title_h + gap + sub_h;
        if has_pill {
            total += gap + 26.0 * s + 84.0 * s;
        }
        let mut y = (sh_px - total) / 2.0;
        let cx = sw_px / 2.0;

        // Orb with glow and highlight.
        let ox = cx - orb / 2.0;
        let orb_rect = rect_ltrb(ox, y, ox + orb, y + orb);
        let glow_rect = rect_ltrb(ox, y + 20.0 * s, ox + orb, y + orb + 20.0 * s);
        paint::glow_rr(pix, glow_rect, 56.0 * s, 62.0 * s, Color::from_rgba8(0, 110, 255, 97));
        paint::fill_rr_radial_circle(
            pix,
            orb_rect,
            56.0 * s,
            ox + orb * 0.32,
            y + orb * 0.28,
            1.0,
            orb * 0.99,
            &[
                (0.0, [217, 236, 255, 255]),
                (0.40, [94, 168, 255, 255]),
                (0.70, [10, 108, 240, 255]),
                (1.0, [64, 56, 200, 255]),
            ],
        );
        paint::inner_top_highlight(pix, orb_rect, 56.0 * s, 2.0 * s, Color::from_rgba8(255, 255, 255, 140));
        let ocx = ox + orb / 2.0;
        let ocy = y + orb / 2.0;
        if view.quiet {
            let d = 52.0 * s;
            let path = paint::rr_path(ocx - d / 2.0, ocy - d / 2.0, d, d, 18.0 * s);
            let p = paint::solid_paint(Color::from_rgba8(255, 255, 255, 158));
            let stroke = Stroke {
                width: 5.0 * s,
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                ..Default::default()
            };
            let tf = Transform::from_rotate_at(45.0, ocx, ocy);
            pix.stroke_path(&path, &p, &stroke, tf, None);
        } else {
            let angle = (now.saturating_duration_since(self.started).as_secs_f32() / 1.1).fract() * std::f32::consts::TAU;
            let r = 28.0 * s;
            paint::ring_arc(pix, ocx, ocy, r, angle - std::f32::consts::FRAC_PI_4, 1.5 * std::f32::consts::PI, Color::from_rgba8(255, 255, 255, 217), 6.0 * s);
        }
        y += orb + 14.0 * s;

        // Title + sub, centered by alignment inside their wrap boxes.
        self.text.draw(pix, &title_spec, lctx.x(96.0), y);
        y += title_h + gap;
        self.text.draw(pix, &sub_spec, cx - 260.0 * s, y);
        y += sub_h;
        if has_pill {
            let pill_y = y + gap + 26.0 * s;
            let pw = 480.0 * s;
            let ph = 84.0 * s;
            let pr = rect_ltrb(cx - pw / 2.0, pill_y, cx + pw / 2.0, pill_y + ph);
            let hot = self.hovered(pr);
            paint::fill_rr(pix, pr, 42.0 * s, if hot { paint::rgb(16, 132, 255) } else { paint::color(BLUE) });
            let label_spec = TextSpec::single(view.action_label.clone(), 30.0 * s, 600, WHITE, 36.0 * s);
            let (tw, th) = self.text.measure(&label_spec);
            self.text.draw(pix, &label_spec, cx - tw / 2.0, pill_y + (ph - th) / 2.0);
            hits.push(Hit {
                rect: [origin.0 + pr.left(), origin.1 + pr.top(), pr.width(), pr.height()],
                action: HitAction::Overlay,
                cursor: CursorKind::Hand,
            });
        }
    }
}

/// Rotated, aspect-fitted bilinear sample of the decoded frame into the
/// stage-sized pixmap.
fn render_video_into(dst: &mut Pixmap, frame: &VideoFrame, target_w: u32, target_h: u32, vr: i32) {
    let (dw, dh) = (dst.width(), dst.height());
    let (fw, fh) = (frame.width as i32, frame.height as i32);
    if fw <= 0 || fh <= 0 || target_w == 0 || target_h == 0 {
        return;
    }
    let sideways = vr.rem_euclid(180) == 90;
    let tw = target_w as f32;
    let th = target_h as f32;
    let pw = if sideways { th } else { tw };
    let ph = if sideways { tw } else { th };
    let rad = -(vr as f32).to_radians();
    let (sin, cos) = rad.sin_cos();
    let src = frame.rgba.as_slice();
    let out = dst.data_mut();
    for y in 0..dh {
        let v = (y as f32 + 0.5) / dh as f32;
        for x in 0..dw {
            let u = (x as f32 + 0.5) / dw as f32;
            let sx = u * tw - tw / 2.0;
            let sy = v * th - th / 2.0;
            let bx = sx * cos - sy * sin + pw / 2.0;
            let by = sx * sin + sy * cos + ph / 2.0;
            let fx = (bx / pw * fw as f32).clamp(0.0, (fw - 1) as f32);
            let fy = (by / ph * fh as f32).clamp(0.0, (fh - 1) as f32);
            let x0 = fx.floor() as i32;
            let y0 = fy.floor() as i32;
            let x1 = (x0 + 1).min(fw - 1);
            let y1 = (y0 + 1).min(fh - 1);
            let fx1 = fx - x0 as f32;
            let fy1 = fy - y0 as f32;
            let i00 = ((y0 * fw + x0) * 4) as usize;
            let i10 = ((y0 * fw + x1) * 4) as usize;
            let i01 = ((y1 * fw + x0) * 4) as usize;
            let i11 = ((y1 * fw + x1) * 4) as usize;
            let o = ((y * dw + x) * 4) as usize;
            for c in 0..3 {
                let top = src[i00 + c] as f32 * (1.0 - fx1) + src[i10 + c] as f32 * fx1;
                let bot = src[i01 + c] as f32 * (1.0 - fx1) + src[i11 + c] as f32 * fx1;
                out[o + c] = (top * (1.0 - fy1) + bot * fy1).round().clamp(0.0, 255.0) as u8;
            }
            out[o + 3] = 255;
        }
    }
}

/// Hit rectangle from design-space coordinates mapped through `ctx`.
/// Clamps stage-local hits to the rounded stage rectangle. The stage mask
/// clips painting; without this, controls scrolled or laid out past the edge
/// keep accepting clicks outside the visible screen.
pub(super) fn clip_hits_to_stage(hits: &mut [Hit], stage: [f32; 4]) {
    let sx = stage[0];
    let sy = stage[1];
    let sr = sx + stage[2];
    let sb = sy + stage[3];
    for h in hits {
        let l = h.rect[0].max(sx);
        let t = h.rect[1].max(sy);
        let r = (h.rect[0] + h.rect[2]).min(sr);
        let b = (h.rect[1] + h.rect[3]).min(sb);
        h.rect = [l, t, (r - l).max(0.0), (b - t).max(0.0)];
    }
}

/// Hit rectangle from a stage-local pixel rect, promoted to window pixels.
pub(super) fn stage_rect_hit(
    origin: (f32, f32),
    r: tiny_skia::Rect,
    action: HitAction,
    cursor: CursorKind,
) -> Hit {
    Hit {
        rect: [
            origin.0 + r.left(),
            origin.1 + r.top(),
            r.width(),
            r.height(),
        ],
        action,
        cursor,
    }
}

pub(super) fn hit_px(ctx: Ctx, x: f32, y: f32, w: f32, h: f32, action: HitAction, cursor: CursorKind) -> Hit {
    let r = ctx.r(x, y, w, h);
    Hit {
        rect: [r.left(), r.top(), r.width(), r.height()],
        action,
        cursor,
    }
}

/// Hit rectangle inside a stage-local layer anchored at `origin` (window px).
#[allow(clippy::too_many_arguments)]
pub(super) fn local_hit(
    origin: (f32, f32),
    s: f32,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    action: HitAction,
    cursor: CursorKind,
) -> Hit {
    Hit {
        rect: [origin.0 + x * s, origin.1 + y * s, w * s, h * s],
        action,
        cursor,
    }
}

fn push_resize_hits(w: f32, h: f32, hits: &mut Vec<Hit>) {
    let edge = 6.0f32;
    let corner = 14.0f32;
    let c = 12.0f32;
    let mut add = |x: f32, y: f32, rw: f32, rh: f32, action: HitAction, cursor: CursorKind| {
        hits.push(Hit {
            rect: [x, y, rw.max(0.0), rh.max(0.0)],
            action,
            cursor,
        });
    };
    // Corners last so they win over edge strips.
    add(c, 0.0, (w - 2.0 * c).max(0.0), edge, HitAction::Resize(ResizeDir::N), CursorKind::SizeNS);
    add(c, h - edge, (w - 2.0 * c).max(0.0), edge, HitAction::Resize(ResizeDir::S), CursorKind::SizeNS);
    add(0.0, c, edge, (h - 2.0 * c).max(0.0), HitAction::Resize(ResizeDir::W), CursorKind::SizeWE);
    add(w - edge, c, edge, (h - 2.0 * c).max(0.0), HitAction::Resize(ResizeDir::E), CursorKind::SizeWE);
    add(w - corner, 0.0, corner, corner, HitAction::Resize(ResizeDir::NE), CursorKind::SizeNESW);
    add(0.0, 0.0, corner, corner, HitAction::Resize(ResizeDir::NW), CursorKind::SizeNWSE);
    add(w - corner, h - corner, corner, corner, HitAction::Resize(ResizeDir::SE), CursorKind::SizeNWSE);
    add(0.0, h - corner, corner, corner, HitAction::Resize(ResizeDir::SW), CursorKind::SizeNESW);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geometry_scales_with_attached_device_inches_and_radius() {
        let base = specs::for_product("iPhone15,4");
        let g = geometry(1280, 1920, &base, None);
        assert!(g.stage_h > g.stage_w);
        // 6.1" diagonal at 272 design px/inch.
        let diagonal = (g.stage_w.powi(2) + g.stage_h.powi(2)).sqrt();
        assert!((diagonal - 6.1 * DESIGN_PX_PER_INCH).abs() < 0.5, "diagonal={diagonal}");
        assert!(g.stage_w <= AREA_PORTRAIT.2 + 0.01 && g.stage_h <= AREA_PORTRAIT.3 + 0.01);
        assert!((g.radius - 55.0 / 393.0 * g.stage_w).abs() < 0.01);

        // Larger model draws larger, smaller model draws smaller.
        let max = specs::for_product("iPhone17,2");
        let g_max = geometry(1280, 1920, &max, None);
        let mini = specs::for_product("iPhone14,4");
        let g_mini = geometry(1280, 1920, &mini, None);
        assert!(g_max.stage_h > g.stage_h && g.stage_h > g_mini.stage_h);
        assert!((g_max.stage_h - AREA_PORTRAIT.3).abs() < 1.0, "6.9in fills the 1704px area");
        // Display corner radius is proportional to the model's own radius.
        assert!((g_mini.radius - 44.0 / 375.0 * g_mini.stage_w).abs() < 0.01);
        assert!(g_max.radius > g.radius && g.radius > g_mini.radius);
    }

    #[test]
    fn geometry_handles_ipad_and_live_frame_aspect() {
        let ipad = specs::for_product("iPad17,1");
        let g = geometry(1280, 1920, &ipad, None);
        // Tablets clamp to the stage area while keeping their aspect and ratio.
        assert!(g.stage_w <= AREA_PORTRAIT.2 + 0.01 && g.stage_h <= AREA_PORTRAIT.3 + 0.01);
        assert!((g.stage_w / g.stage_h - ipad.aspect()).abs() < 0.01);
        assert!((g.radius - 30.0 / 834.0 * g.stage_w).abs() < 0.01);
        let gl = geometry(2480, 1920, &ipad, None);
        assert!(gl.stage_w > gl.stage_h);
        assert!(gl.stage_w <= AREA_LANDSCAPE.2 + 0.01 && gl.stage_h <= AREA_LANDSCAPE.3 + 0.01);
        assert!((gl.stage_w / gl.stage_h - 1.0 / ipad.aspect()).abs() < 0.01);
        // A rotated stream frame drives the stage shape even before the spec
        // knows that orientation.
        let rotated = geometry(1280, 1920, &ipad, Some(19.5 / 9.0));
        assert!((rotated.stage_w / rotated.stage_h - 19.5 / 9.0).abs() < 0.01);
        // Letterboxed window still maps the virtual frame uniformly.
        let boxed = geometry(1000, 1000, &ipad, None);
        assert!((boxed.ctx.s - 1000.0 / 1920.0).abs() < 1e-4);
        assert!((boxed.ctx.tx - (1000.0 - 1280.0 * boxed.ctx.s) / 2.0).abs() < 0.01);
    }

    #[test]
    fn transparent_backdrop_and_top_drag_handle() {
        let mut renderer = Renderer::new();
        let mut state = UiState::default();
        let mut pix = Pixmap::new(679, 1019).unwrap();
        let snapshot = VideoSnapshot { frame: None, display: None };
        let out = renderer.render(&mut pix, &mut state, &snapshot, Instant::now(), None, false);

        // Outside the stage, rail and overlays the layered window stays clear.
        assert_eq!(pix.pixel(2, 2).unwrap().alpha(), 0);
        assert_eq!(pix.pixel(677, 2).unwrap().alpha(), 0);

        let drag = out
            .hits
            .iter()
            .find(|h| h.action == HitAction::DragWindow)
            .expect("drag handle hit");
        assert_eq!(drag.cursor, CursorKind::SizeAll);
        let top = out
            .hits
            .iter()
            .filter(|h| !matches!(h.action, HitAction::Resize(_) | HitAction::Stage))
            .map(|h| h.rect[1])
            .fold(f32::INFINITY, f32::min);
        assert!((drag.rect[1] - top).abs() < 0.01, "drag handle is the top-most button");
    }

    #[test]
    fn settings_sheet_exposes_idle_timeout_row_inside_stage() {
        let mut renderer = Renderer::new();
        let mut state = UiState {
            settings_open: true,
            settings: crate::ui::state::SettingsState {
                idle_seconds: 0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pix = Pixmap::new(679, 1019).unwrap();
        let snapshot = VideoSnapshot { frame: None, display: None };
        let now = Instant::now() + std::time::Duration::from_millis(400);
        let out = renderer.render(&mut pix, &mut state, &snapshot, now, None, false);
        let stage = out.stage;
        let row = out
            .hits
            .iter()
            .find(|h| h.action == HitAction::SettingsRow(SettingsRowKind::IdleTimeout))
            .expect("idle timeout row");
        assert!(row.rect[0] >= stage[0] && row.rect[1] >= stage[1]);
        assert!(row.rect[0] + row.rect[2] <= stage[0] + stage[2] + 0.01);
        assert!(row.rect[1] + row.rect[3] <= stage[1] + stage[3] + 0.01);
        let cta = out
            .hits
            .iter()
            .find(|h| h.action == HitAction::SettingsClose)
            .expect("close pill");
        assert!(cta.rect[1] + cta.rect[3] <= stage[1] + stage[3] + 0.01);
    }

    #[test]
    fn settings_repair_row_is_only_hittable_with_usb_presence() {
        for present in [false, true] {
            let mut renderer = Renderer::new();
            let mut state = UiState {
                settings_open: true,
                usb_present: present,
                ..Default::default()
            };
            let mut pix = Pixmap::new(679, 1019).unwrap();
            let snapshot = VideoSnapshot { frame: None, display: None };
            let now = Instant::now() + std::time::Duration::from_millis(400);
            let out = renderer.render(&mut pix, &mut state, &snapshot, now, None, false);
            let repair = out
                .hits
                .iter()
                .find(|h| h.action == HitAction::SettingsRow(SettingsRowKind::Repair));
            assert_eq!(
                repair.is_some(),
                present,
                "Re-pair row hit must follow USB presence"
            );
            // The rest of the sheet stays interactive in both states.
            assert!(out
                .hits
                .iter()
                .any(|h| h.action == HitAction::SettingsRow(SettingsRowKind::IdleTimeout)));
            assert!(out.hits.iter().any(|h| h.action == HitAction::SettingsClose));
        }
    }

    #[test]
    fn notifications_render_inside_the_phone_stage() {
        let mut renderer = Renderer::new();
        let now = Instant::now();
        let mut state = UiState::default();
        state.toast("Tersambung ke iPhone", crate::ui::state::ToastKind::Success, now);
        let mut pix = Pixmap::new(679, 1019).unwrap();
        let snapshot = VideoSnapshot { frame: None, display: None };
        let out = renderer.render(
            &mut pix,
            &mut state,
            &snapshot,
            now + std::time::Duration::from_millis(600),
            None,
            false,
        );
        let [sx, sy, sw, sh] = out.stage;
        // The tinted app-icon tile sits near the top of the stage, over the
        // dark overlay; without the banner this pixel would be near-black.
        let px = (sx + sw * 0.1158) as u32;
        let py = (sy + sh * 0.0505) as u32;
        let c = pix.pixel(px, py).unwrap();
        assert!(c.green() > 140 && c.alpha() == 255, "banner tile {:?}", (c.red(), c.green(), c.blue(), c.alpha()));
        assert_eq!(pix.pixel((sx + 1.0) as u32, (sy + 1.0) as u32).unwrap().alpha(), 0);
    }

    #[test]
    fn video_sampling_keeps_pixel_at_identity() {
        let mut dst = Pixmap::new(4, 8).unwrap();
        let frame = VideoFrame {
            width: 2,
            height: 4,
            rgba: std::sync::Arc::new([200u8, 100, 50, 255].repeat(8)),
            generation: 1,
        };
        render_video_into(&mut dst, &frame, 2, 4, 0);
        for px in dst.data().as_chunks::<4>().0 {
            assert_eq!((px[0], px[1], px[2], px[3]), (200, 100, 50, 255));
        }
    }

    #[test]
    fn rotate_90_swaps_and_turns_the_source() {
        // 2x1 frame: left pixel red, right pixel blue. Rotating 90 CW puts the
        // left pixel at the top of a 1x2 output.
        let mut rgba = vec![255u8, 0, 0, 255, 0, 0, 255, 255];
        // Source frame is 2 wide, 1 tall; target after 90deg swap is 1x2.
        let frame = VideoFrame { width: 2, height: 1, rgba: std::sync::Arc::new(std::mem::take(&mut rgba)), generation: 1 };
        let mut dst = Pixmap::new(3, 6).unwrap();
        render_video_into(&mut dst, &frame, 1, 2, 90);
        let top = &dst.data()[0..4];
        let bottom = &dst.data()[(5 * 3) * 4..(5 * 3) * 4 + 4];
        let (tr, br) = (top[0] > 200 && top[2] < 50, bottom[2] > 200 && bottom[0] < 50);
        assert!(tr && br, "top={top:?} bottom={bottom:?}");
    }
}
