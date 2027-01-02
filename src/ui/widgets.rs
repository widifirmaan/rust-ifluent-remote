//! Widgets painted into the stage or the full window: the glass rail,
//! in-screen notification banners, clipboard progress card and the settings
//! panel. Layout follows the reference UI rules in design pixels.

use std::time::{Duration, Instant};

use tiny_skia::{Color, Pixmap};

use super::icons;
use super::paint::{self, rect_ltrb, Ctx};
use super::render::{
    hit_px, local_hit, stage_rect_hit, CursorKind, Geo, Hit, HitAction, Renderer, SettingsRowKind,
    BLUE, INK,
};
use super::state::{
    idle_timeout_label, ClipKind, ToastKind, UiState, NOTICE_LIFETIME, TOAST_FADE,
    TOAST_LIFETIME,
};
use super::text::TextSpec;

pub(super) fn with_alpha(rgba: [u8; 4], k: f32) -> [u8; 4] {
    [
        rgba[0],
        rgba[1],
        rgba[2],
        (rgba[3] as f32 * k.clamp(0.0, 1.0)).round() as u8,
    ]
}

struct RailItem<'a> {
    symbol: &'a str,
    action: HitAction,
    enabled: bool,
    alpha: f32,
    flash: bool,
}

const ALERT_TOP: f32 = 28.0;
const ALERT_GAP: f32 = 12.0;
const ALERT_MAX_VISIBLE: usize = 3;
const ALERT_ENTER: f32 = 0.34;
const ALERT_FADE: Duration = Duration::from_millis(350);

/// One in-screen notification banner derived from toast/notice state.
#[derive(Clone, Debug)]
struct AlertEntry {
    message: String,
    kind: ToastKind,
    created: Instant,
    lifetime: Duration,
    fade: Duration,
}

fn notice_kind(kind: &str) -> ToastKind {
    match kind {
        "error" => ToastKind::Error,
        "warning" | "warn" => ToastKind::Warn,
        "success" => ToastKind::Success,
        _ => ToastKind::Info,
    }
}

/// Merges the sidebar notice and transient toasts into one ordered stack.
/// The same event often raises both with the same message; the notice wins so
/// only one banner appears. Newest banners sit on top; the stack is bounded.
fn alert_entries(state: &UiState) -> Vec<AlertEntry> {
    let mut entries: Vec<AlertEntry> = Vec::new();
    if let Some(n) = &state.notice {
        let created = n.expires.checked_sub(NOTICE_LIFETIME).unwrap_or(n.expires);
        entries.push(AlertEntry {
            message: n.message.clone(),
            kind: notice_kind(n.kind),
            created,
            lifetime: NOTICE_LIFETIME,
            fade: ALERT_FADE,
        });
    }
    for t in &state.toasts {
        if entries.iter().any(|e| e.message == t.message) {
            continue;
        }
        entries.push(AlertEntry {
            message: t.message.clone(),
            kind: t.kind,
            created: t.created,
            lifetime: TOAST_LIFETIME + TOAST_FADE,
            fade: TOAST_FADE,
        });
    }
    entries.sort_by_key(|e| std::cmp::Reverse(e.created));
    entries.truncate(ALERT_MAX_VISIBLE);
    entries
}

/// App-icon tile gradient stops (top, bottom) for each alert severity.
fn alert_tint(kind: ToastKind) -> ([u8; 3], [u8; 3]) {
    match kind {
        ToastKind::Info => ([74, 174, 255], [0, 98, 224]),
        ToastKind::Success => ([96, 224, 128], [22, 158, 62]),
        ToastKind::Warn => ([255, 194, 76], [218, 124, 0]),
        ToastKind::Error => ([255, 116, 106], [214, 38, 30]),
    }
}

impl Renderer {
    /// Floating glass rail. `wizard` paints the single window-control group
    /// of the wizard; otherwise the device groups plus tools.
    pub(super) fn draw_rail(
        &mut self,
        pix: &mut Pixmap,
        geo: &Geo,
        state: &UiState,
        hits: &mut Vec<Hit>,
        wizard: bool,
    ) {
        let ctx = geo.ctx;
        let s = ctx.s;
        let landscape = pix.width() > pix.height();
        // Half the original gap (portrait 42 -> 21, landscape 52 -> 26),
        // anchored to the actual device stage right edge so the rail tracks
        // the dynamic screen size.
        let gap = if landscape { 26.0 } else { 21.0 };
        let rail_x = geo.stage_x + geo.stage_w + gap;
        // Unlock through brightness (and extra hardware buttons) follow the
        // live stream and lock out while any modal owns the stage. Settings
        // stays reachable unless the cable prompt is on top.
        let controls = state.connected
            && state.media_running
            && !state.settings_open
            && !state.cable_modal_open
            && !state.wizard_open
            && !state.confirm_open;
        let settings_enabled = !state.cable_modal_open && !state.wizard_open && !state.confirm_open;

        let mut groups: Vec<Vec<RailItem>> = vec![vec![RailItem {
            symbol: "drag",
            action: HitAction::DragWindow,
            enabled: true,
            alpha: 1.0,
            flash: false,
        }]];
        if wizard {
            groups.push(vec![
                RailItem {
                    symbol: "close",
                    action: HitAction::WizardClose,
                    enabled: true,
                    alpha: 1.0,
                    flash: false,
                },
                RailItem {
                    symbol: "minimize",
                    action: HitAction::Minimize,
                    enabled: true,
                    alpha: 1.0,
                    flash: false,
                },
            ]);
        } else {
            groups.push(vec![
                RailItem {
                    symbol: "close",
                    action: HitAction::Close,
                    enabled: true,
                    alpha: 1.0,
                    flash: false,
                },
                RailItem {
                    symbol: "minimize",
                    action: HitAction::Minimize,
                    enabled: true,
                    alpha: 1.0,
                    flash: false,
                },
            ]);
            let flash_id = state.flash_button.as_ref().map(|(id, _)| id.as_str());
            let mut home = vec![RailItem {
                symbol: "unlock",
                action: HitAction::Unlock,
                enabled: controls,
                alpha: 1.0,
                flash: flash_id == Some("unlock"),
            }];
            let mut audio = Vec::new();
            let mut brightness = Vec::new();
            let mut extra = Vec::new();
            for b in &state.buttons {
                let item = RailItem {
                    symbol: &b.symbol,
                    action: HitAction::RailButton(b.id.clone()),
                    enabled: controls,
                    alpha: 1.0,
                    flash: flash_id == Some(b.id.as_str()),
                };
                match b.id.as_str() {
                    "home" | "lock" => home.push(item),
                    "volume_up" | "volume_down" | "mute" => audio.push(item),
                    "brightness_up" | "brightness_down" => brightness.push(item),
                    _ => extra.push(item),
                }
            }
            groups.push(home);
            groups.push(audio);
            groups.push(brightness);
            groups.push(extra);
            groups.push(vec![RailItem {
                symbol: "settings",
                action: HitAction::SettingsToggle,
                enabled: settings_enabled,
                alpha: 1.0,
                flash: false,
            }]);
        }

        // Scale the stack uniformly when the stage top leaves less vertical
        // room than the rail needs, keeping it anchored to the stage top
        // instead of letting the last groups run past the window bottom.
        let total_h: f32 = groups
            .iter()
            .filter(|g| !g.is_empty())
            .map(|g| g.len() as f32 * 88.0 + 23.0 + 24.0)
            .sum();
        let frame_h = pix.height() as f32 / s;
        let avail = (frame_h - geo.stage_y - 16.0).max(80.0);
        let k = (avail / total_h.max(1.0)).clamp(0.4, 1.0);
        let mut offset = 0.0;
        for group in &groups {
            if group.is_empty() {
                continue;
            }
            // `padding: 10px` + 1.5px border around 88px buttons.
            let gh = group.len() as f32 * 88.0 + 23.0;
            let gy = geo.stage_y + offset * k;
            let ghk = gh * k;
            let gr = ctx.r(rail_x, gy, 104.0 * k, ghk);
            let grad = ghk * s / 2.0;
            paint::fill_rr_vgrad(
                pix,
                gr,
                grad,
                &[
                    (0.0, [236, 229, 247, 189]),
                    (0.14, [190, 178, 214, 158]),
                    (0.55, [174, 162, 200, 158]),
                    (0.88, [198, 184, 216, 168]),
                    (1.0, [228, 216, 238, 189]),
                ],
            );
            paint::inner_top_highlight(pix, gr, grad, 2.0 * s * k, Color::from_rgba8(255, 255, 255, 140));
            paint::inner_bottom_highlight(pix, gr, grad, 2.0 * s * k, Color::from_rgba8(255, 255, 255, 56));
            paint::stroke_rr(pix, gr, grad, Color::from_rgba8(255, 255, 255, 128), 1.5 * s * k);

            for (i, item) in group.iter().enumerate() {
                let bx = rail_x + 10.0 * k;
                let by = gy + (11.5 + i as f32 * 88.0) * k;
                let bw = 84.0 * k;
                let bh = 88.0 * k;
                let br = ctx.r(bx, by, bw, bh);
                let hot = item.enabled && self.hovered(br);
                if item.flash || hot {
                    let bg = if item.flash {
                        Color::from_rgba8(0, 122, 255, 82)
                    } else {
                        Color::from_rgba8(255, 255, 255, 77)
                    };
                    paint::fill_rr(pix, br, 42.0 * s * k, bg);
                }
                let a = item.alpha * if item.enabled { 1.0 } else { 0.36 };
                let ink = Color::from_rgba8(17, 17, 17, (255.0 * a.clamp(0.0, 1.0)).round() as u8);
                icons::draw(
                    pix,
                    item.symbol,
                    ctx.x(bx + 25.0 * k),
                    ctx.y(by + 27.0 * k),
                    34.0 * s * k,
                    1.9,
                    ink,
                );
                let (action, cursor) = if item.enabled {
                    let cursor = if item.action == HitAction::DragWindow {
                        CursorKind::SizeAll
                    } else {
                        CursorKind::Hand
                    };
                    (item.action.clone(), cursor)
                } else {
                    (HitAction::Block, CursorKind::Arrow)
                };
                hits.push(hit_px(ctx, bx, by, bw, bh, action, cursor));
            }
            offset += gh + 24.0;
        }
    }

    /// iOS-style notification banners inside the phone screen. Painted in
    /// stage-local coordinates after every stage layer so the stage mask clips
    /// the slide-in from the top edge and nothing leaks onto the window.
    pub(super) fn draw_alerts(
        &mut self,
        pix: &mut Pixmap,
        lctx: Ctx,
        geo: &Geo,
        state: &UiState,
        now: Instant,
    ) {
        let entries = alert_entries(state);
        if entries.is_empty() {
            return;
        }
        let s = lctx.s;
        let w = (geo.stage_w - 48.0).clamp(200.0, 720.0);
        let x = (geo.stage_w - w) / 2.0;
        let text_x = x + 118.0;
        let text_w = (w - 118.0 - 26.0).max(80.0);
        let mut y = ALERT_TOP;

        for e in &entries {
            let age = now.saturating_duration_since(e.created).as_secs_f32();
            let life = e.lifetime.as_secs_f32();
            let fade = e.fade.as_secs_f32().max(0.001);
            let enter = paint::ease_out((age / ALERT_ENTER).clamp(0.0, 1.0));
            let exit = paint::ease_out(((age - (life - fade)) / fade).clamp(0.0, 1.0));
            let a = enter * (1.0 - exit);
            let a8 = |v: f32| (v * a).round().clamp(0.0, 255.0) as u8;

            let msg = TextSpec::single(
                e.message.clone(),
                25.0 * s,
                400,
                with_alpha([42, 42, 50, 255], a),
                33.0 * s,
            )
            .wrap(text_w * s);
            let (_, msg_h) = self.text.measure(&msg);
            let h = (17.0 + 32.0 + 5.0 + msg_h / s + 18.0).max(116.0);
            let slide = ((1.0 - enter) + exit) * (h + 44.0);
            let y_here = y;
            y += h + ALERT_GAP;
            if a <= 0.001 {
                continue;
            }
            let ty = y_here - slide;
            let card = lctx.r(x, ty, w, h);
            let radius = 42.0 * s;
            paint::shadow_rr(
                pix,
                card,
                radius,
                40.0 * s,
                14.0 * s,
                Color::from_rgba8(0, 0, 0, a8(82.0)),
            );
            paint::fill_rr_vgrad(
                pix,
                card,
                radius,
                &[
                    (0.0, [252, 252, 254, a8(244.0)]),
                    (1.0, [236, 236, 243, a8(232.0)]),
                ],
            );
            paint::inner_top_highlight(
                pix,
                card,
                radius,
                1.2 * s,
                Color::from_rgba8(255, 255, 255, a8(230.0)),
            );
            paint::stroke_rr(
                pix,
                card,
                radius,
                Color::from_rgba8(255, 255, 255, a8(190.0)),
                1.2 * s,
            );

            let tile_x = x + 18.0;
            let tile_y = ty + 18.0;
            let tile = lctx.r(tile_x, tile_y, 80.0, 80.0);
            let (hi, lo) = alert_tint(e.kind);
            paint::fill_rr_vgrad(
                pix,
                tile,
                20.0 * s,
                &[
                    (0.0, [hi[0], hi[1], hi[2], a8(255.0)]),
                    (1.0, [lo[0], lo[1], lo[2], a8(255.0)]),
                ],
            );
            paint::inner_top_highlight(
                pix,
                tile,
                20.0 * s,
                1.2 * s,
                Color::from_rgba8(255, 255, 255, a8(95.0)),
            );
            paint::stroke_rr(
                pix,
                tile,
                20.0 * s,
                Color::from_rgba8(255, 255, 255, a8(105.0)),
                1.0 * s,
            );
            icons::draw(
                pix,
                "waveform",
                lctx.x(tile_x + 19.0),
                lctx.y(tile_y + 19.0),
                42.0 * s,
                2.4,
                Color::from_rgba8(255, 255, 255, a8(255.0)),
            );

            let title = TextSpec::single(
                "iFluent Remote",
                26.0 * s,
                700,
                with_alpha([15, 15, 20, 255], a),
                32.0 * s,
            );
            let (tw, th) = self.text.draw(pix, &title, lctx.x(text_x), lctx.y(ty + 17.0));
            let stamp = TextSpec::single(
                "sekarang",
                21.0 * s,
                500,
                with_alpha([116, 116, 128, 255], a),
                28.0 * s,
            );
            let (_, sh) = self.text.measure(&stamp);
            self.text.draw(
                pix,
                &stamp,
                lctx.x(text_x) + tw + 12.0 * s,
                lctx.y(ty + 17.0) + (th - sh).max(0.0),
            );
            self.text.draw(
                pix,
                &msg,
                lctx.x(text_x),
                lctx.y(ty + 17.0 + 32.0 + 5.0),
            );
        }
    }

    /// Clipboard progress card, painted in stage-local coordinates.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw_clip(
        &mut self,
        pix: &mut Pixmap,
        lctx: Ctx,
        origin: (f32, f32),
        geo: &Geo,
        state: &UiState,
        now: Instant,
        hits: &mut Vec<Hit>,
    ) {
        let s = lctx.s;
        let clip = &state.clip;
        let t = (now.saturating_duration_since(self.clip_start).as_secs_f32() / 0.28).clamp(0.0, 1.0);
        let e = paint::ease_out(t);
        let a = e;
        let dy = 16.0 * (1.0 - e);
        let cw = 690.0f32.min(geo.stage_w - 96.0);
        let ch = 164.0f32;
        let cx = (geo.stage_w - cw) / 2.0;
        let cy = geo.stage_h - 267.0 - ch + dy;
        let card = lctx.r(cx, cy, cw, ch);
        let radius = 50.0 * s;
        paint::shadow_rr(
            pix,
            card,
            radius,
            48.0 * s,
            18.0 * s,
            Color::from_rgba8(0, 0, 0, (71.0 * a).round() as u8),
        );
        paint::fill_rr_vgrad(
            pix,
            card,
            radius,
            &[
                (0.0, [252, 250, 253, (240.0 * a).round() as u8]),
                (1.0, [243, 241, 247, (230.0 * a).round() as u8]),
            ],
        );
        paint::inner_top_highlight(
            pix,
            card,
            radius,
            1.0 * s,
            Color::from_rgba8(255, 255, 255, (230.0 * a).round() as u8),
        );
        paint::stroke_rr(
            pix,
            card,
            radius,
            Color::from_rgba8(255, 255, 255, (179.0 * a).round() as u8),
            1.0 * s,
        );

        let content_l = cx + 44.0;
        let content_t = cy + 28.0;
        // 44px close button; `margin: -4px -10px 0 0` against the 44px padding.
        let bx = cx + cw - 78.0;
        let by = cy + 24.0;
        let br = lctx.r(bx, by, 44.0, 44.0);
        let brw = rect_ltrb(
            br.left() + origin.0,
            br.top() + origin.1,
            br.right() + origin.0,
            br.bottom() + origin.1,
        );
        if self.hovered(brw) {
            paint::fill_rr(pix, br, 22.0 * s, Color::from_rgba8(0, 0, 0, (20.0 * a).round() as u8));
        }
        icons::draw(
            pix,
            "close",
            lctx.x(bx + 9.0),
            lctx.y(by + 9.0),
            26.0 * s,
            2.2,
            Color::from_rgba8(28, 28, 30, (255.0 * a).round() as u8),
        );
        hits.push(local_hit(
            origin,
            s,
            bx,
            by,
            44.0,
            44.0,
            HitAction::ClipCancel,
            CursorKind::Hand,
        ));

        let max_title = (bx - 18.0 - content_l).max(0.0) * s;
        let title_color = with_alpha([21, 21, 24, 255], a);
        let title_txt = self.text.fit_single_line(&clip.title, 30.0 * s, 700, title_color, 36.0 * s, max_title);
        let title_spec = TextSpec::single(title_txt, 30.0 * s, 700, title_color, 36.0 * s);
        self.text.draw(pix, &title_spec, lctx.x(content_l), lctx.y(content_t));
        let sub_color = with_alpha([92, 92, 102, 255], a);
        let sub_txt = self.text.fit_single_line(&clip.sub, 20.0 * s, 400, sub_color, 26.0 * s, max_title);
        let sub_spec = TextSpec::single(sub_txt, 20.0 * s, 400, sub_color, 26.0 * s);
        self.text.draw(pix, &sub_spec, lctx.x(content_l), lctx.y(content_t + 40.0));

        let track_y = content_t + 66.0 + 28.0;
        let track_w = cw - 88.0;
        let track = lctx.r(content_l, track_y, track_w, 12.0);
        paint::fill_rr(pix, track, 6.0 * s, Color::from_rgba8(0, 0, 0, (28.0 * a).round() as u8));
        let pct = (self.clip_pct / 100.0).clamp(0.0, 1.0);
        if pct > 0.0 {
            let fill = lctx.r(content_l, track_y, (track_w * pct).max(1.0), 12.0);
            let rgbc = match clip.kind {
                ClipKind::Done => [52, 199, 89],
                ClipKind::Cancelled => [142, 142, 147],
                ClipKind::Error => [255, 59, 48],
                ClipKind::Progress | ClipKind::Info => [0, 122, 255],
            };
            paint::fill_rr(
                pix,
                fill,
                6.0 * s,
                Color::from_rgba8(rgbc[0], rgbc[1], rgbc[2], (255.0 * a).round() as u8),
            );
        }
    }

    /// Settings sheet inside the stage, painted in stage-local coordinates.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw_settings(
        &mut self,
        pix: &mut Pixmap,
        lctx: Ctx,
        origin: (f32, f32),
        geo: &Geo,
        state: &UiState,
        now: Instant,
        hits: &mut Vec<Hit>,
    ) {
        let t = (now.saturating_duration_since(self.settings_start).as_secs_f32() / 0.30).clamp(0.0, 1.0);
        let e = paint::ease_out(t);
        let dy = 16.0 * (1.0 - e);
        let a = e;
        const PW: f32 = 722.0;
        const PH: f32 = 827.0;
        const MARGIN: f32 = 16.0;
        // Scale the whole sheet down when the attached device stage is
        // narrower or shorter than the base panel, so it always fits inside
        // the screen with a margin and stays centered on the screen.
        let k = ((geo.stage_w - 2.0 * MARGIN) / PW)
            .min((geo.stage_h - 2.0 * MARGIN) / PH)
            .clamp(0.05, 1.0);
        let panel_stage_x = (geo.stage_w - PW * k) / 2.0;
        let panel_stage_y = (geo.stage_h - PH * k) / 2.0 + dy;
        let lctx = Ctx {
            s: lctx.s * k,
            tx: lctx.x(panel_stage_x),
            ty: lctx.y(panel_stage_y),
        };
        let s = lctx.s;
        let pw = PW;
        let ph = PH;
        let panel = lctx.r(0.0, 0.0, pw, ph);
        let radius = 68.0 * s;
        paint::shadow_rr(
            pix,
            panel,
            radius,
            80.0 * s,
            34.0 * s,
            Color::from_rgba8(0, 0, 0, (92.0 * a).round() as u8),
        );
        paint::fill_rr_vgrad(
            pix,
            panel,
            radius,
            &[
                (0.0, [236, 238, 250, (242.0 * a).round() as u8]),
                (1.0, [226, 225, 242, (237.0 * a).round() as u8]),
            ],
        );
        paint::inner_top_highlight(
            pix,
            panel,
            radius,
            1.0 * s,
            Color::from_rgba8(255, 255, 255, (217.0 * a).round() as u8),
        );
        paint::stroke_rr(
            pix,
            panel,
            radius,
            Color::from_rgba8(255, 255, 255, (153.0 * a).round() as u8),
            1.5 * s,
        );
        hits.push(stage_rect_hit(origin, panel, HitAction::Block, CursorKind::Arrow));

        let inner_x = 54.0;
        let inner_w = 614.0;
        let mut y = 54.0;
        let title = TextSpec::single("Pengaturan", 44.0 * s, 700, with_alpha([15, 15, 18, 255], a), 48.0 * s);
        self.text.draw(pix, &title, lctx.x(inner_x), lctx.y(y));
        y += 48.0 + 24.0;

        let device = state.device_name().to_string();
        let conn = state.connection_label();
        let idle = idle_timeout_label(state.settings.idle_seconds);
        let rows: [(Option<SettingsRowKind>, String, String); 5] = [
            (Some(SettingsRowKind::Repair), device, "Re-pair".into()),
            (Some(SettingsRowKind::Tailscale), "Tailscale".into(), "Ganti".into()),
            (Some(SettingsRowKind::Cred), "PIN / Password".into(), String::new()),
            (Some(SettingsRowKind::IdleTimeout), "Hentikan layar".into(), idle),
            (None, "Koneksi".into(), conn),
        ];
        let cred_focus = state.focus == super::state::FocusField::SettingsCred;
        for (i, (kind, label, action)) in rows.iter().enumerate() {
            let ry = y + i as f32 * 106.0;
            let r = lctx.r(inner_x, ry, inner_w, 86.0);
            let rw = rect_ltrb(
                r.left() + origin.0,
                r.top() + origin.1,
                r.right() + origin.0,
                r.bottom() + origin.1,
            );
            let row_enabled = *kind != Some(SettingsRowKind::Repair) || state.usb_present;
            let hot = row_enabled && kind.is_some() && self.hovered(rw);
            let bg: [u8; 4] = if hot || (cred_focus && *kind == Some(SettingsRowKind::Cred)) {
                [250, 250, 252, 255]
            } else {
                [255, 255, 255, 255]
            };
            paint::shadow_rr(
                pix,
                r,
                43.0 * s,
                3.0 * s,
                1.0 * s,
                Color::from_rgba8(0, 0, 0, (13.0 * a).round() as u8),
            );
            paint::fill_rr(
                pix,
                r,
                43.0 * s,
                Color::from_rgba8(bg[0], bg[1], bg[2], (255.0 * a).round() as u8),
            );
            if cred_focus && *kind == Some(SettingsRowKind::Cred) {
                paint::stroke_rr(
                    pix,
                    r,
                    43.0 * s,
                    Color::from_rgba8(0, 122, 255, (220.0 * a).round() as u8),
                    2.0 * s,
                );
            }
            if *kind == Some(SettingsRowKind::Cred) {
                let lab_spec = TextSpec::single(
                    label.clone(),
                    28.0 * s,
                    500,
                    with_alpha(INK, a),
                    36.0 * s,
                );
                let (_, lh) = self.measure(&lab_spec);
                self.text.draw(
                    pix,
                    &lab_spec,
                    r.left() + 32.0 * s,
                    r.top() + (r.height() - lh) / 2.0,
                );
                let shown = if state.settings_secret.is_empty() {
                    "Kosong = tanpa".to_string()
                } else {
                    "•".repeat(state.settings_secret.chars().count().min(18))
                };
                let shown_color = if state.settings_secret.is_empty() {
                    with_alpha([110, 110, 122, 255], a)
                } else {
                    with_alpha(INK, a)
                };
                let val_spec = TextSpec::single(shown, 26.0 * s, 500, shown_color, 34.0 * s);
                let (vw, vh) = self.measure(&val_spec);
                let vx = r.right() - 32.0 * s - vw;
                let vy = r.top() + (r.height() - vh) / 2.0;
                if cred_focus && state.field_selected && !state.settings_secret.is_empty() {
                    let sel = rect_ltrb(
                        vx - 2.0 * s,
                        vy - 1.0 * s,
                        vx + vw + 2.0 * s,
                        vy + vh + 1.0 * s,
                    );
                    paint::fill_rr(
                        pix,
                        sel,
                        5.0 * s,
                        Color::from_rgba8(0, 122, 255, (64.0 * a).round() as u8),
                    );
                }
                self.text.draw(pix, &val_spec, vx, vy);
                if cred_focus
                    && !state.field_selected
                    && (now.saturating_duration_since(state.field_blink).as_millis() / 530)
                        .is_multiple_of(2)
                {
                    let caret = rect_ltrb(r.right() - 28.0 * s, r.top() + 24.0 * s, r.right() - 26.0 * s, r.bottom() - 24.0 * s);
                    paint::fill_rr(pix, caret, 1.0 * s, Color::from_rgba8(0, 122, 255, 230));
                }
                hits.push(stage_rect_hit(
                    origin,
                    r,
                    HitAction::SettingsRow(SettingsRowKind::Cred),
                    CursorKind::Hand,
                ));
                continue;
            }
            let label_color = if row_enabled {
                with_alpha(INK, a)
            } else {
                with_alpha([110, 110, 122, 255], a)
            };
            let action_color = if row_enabled {
                with_alpha(BLUE, a)
            } else {
                with_alpha([150, 150, 158, 255], a)
            };
            let act_spec = TextSpec::single(action.clone(), 28.0 * s, 600, action_color, 36.0 * s);
            let (aw, ah) = self.measure(&act_spec);
            let max_label = ((inner_w - 64.0) * s - aw - 20.0 * s).max(0.0);
            let text = self.text.fit_single_line(label, 28.0 * s, 500, label_color, 36.0 * s, max_label);
            let lab_spec = TextSpec::single(text, 28.0 * s, 500, label_color, 36.0 * s);
            let (_, lh) = self.measure(&lab_spec);
            self.text.draw(pix, &lab_spec, r.left() + 32.0 * s, r.top() + (r.height() - lh) / 2.0);
            self.text.draw(
                pix,
                &act_spec,
                r.right() - 32.0 * s - aw,
                r.top() + (r.height() - ah) / 2.0,
            );
            if let Some(kind) = kind {
                if row_enabled {
                    hits.push(stage_rect_hit(
                        origin,
                        r,
                        HitAction::SettingsRow(*kind),
                        CursorKind::Hand,
                    ));
                }
            }
        }

        // pill: 5 rows (86px, gap 20) + 41px panel-rows margin before the CTA.
        let pill_y = y + 510.0 + 41.0;
        let pill = lctx.r(inner_x, pill_y, inner_w, 96.0);
        let pw_rect = rect_ltrb(
            pill.left() + origin.0,
            pill.top() + origin.1,
            pill.right() + origin.0,
            pill.bottom() + origin.1,
        );
        let hot = self.hovered(pw_rect);
        let fill = if hot { [18, 134, 255] } else { [0, 122, 255] };
        paint::fill_rr(
            pix,
            pill,
            48.0 * s,
            Color::from_rgba8(fill[0], fill[1], fill[2], (255.0 * a).round() as u8),
        );
        let cta = if state.settings_credential_dirty() { "Simpan" } else { "Selesai" };
        let label = TextSpec::single(cta, 30.0 * s, 600, with_alpha([255, 255, 255, 255], a), 36.0 * s);
        let (tw, th) = self.measure(&label);
        self.text.draw(pix, &label, pill.left() + (pill.width() - tw) / 2.0, pill.top() + (pill.height() - th) / 2.0);
        hits.push(stage_rect_hit(
            origin,
            pill,
            HitAction::SettingsClose,
            CursorKind::Hand,
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alerts_dedupe_notice_and_toast_with_same_message() {
        let now = Instant::now();
        let mut state = UiState::default();
        state.toast("Koneksi gagal", ToastKind::Error, now);
        state.sidebar_notice("Koneksi gagal", "error", now);
        let entries = alert_entries(&state);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].message, "Koneksi gagal");
        assert_eq!(entries[0].kind, ToastKind::Error);
        assert_eq!(entries[0].lifetime, NOTICE_LIFETIME);
    }

    #[test]
    fn upload_error_event_and_notice_show_one_banner() {
        let now = Instant::now();
        let mut state = UiState::default();
        state.on_engine_event(
            "upload",
            &serde_json::json!({
                "phase": "error",
                "done": 0,
                "total": 86,
                "pct": 0,
                "name": "a.txt",
                "error": "File system operation failed"
            }),
            now,
        );
        assert_eq!(state.clip.kind, ClipKind::Error);
        assert_eq!(state.clip.title, "Gagal mengirim file");
        assert!(state.toasts.is_empty());
        state.on_engine_event(
            "notice",
            &serde_json::json!({
                "kind": "error",
                "message": "Gagal mengirim a.txt: File system operation failed"
            }),
            now,
        );
        let entries = alert_entries(&state);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].message, "Gagal mengirim a.txt: File system operation failed");
    }

    #[test]
    fn alerts_are_newest_first_and_capped() {
        let t0 = Instant::now();
        let mut state = UiState::default();
        for (i, msg) in ["first", "second", "third", "fourth"].iter().enumerate() {
            state.toast(msg, ToastKind::Info, t0 + Duration::from_millis(i as u64 * 10));
        }
        let entries = alert_entries(&state);
        let msgs: Vec<&str> = entries.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(msgs, ["fourth", "third", "second"]);
    }

    #[test]
    fn alert_kinds_follow_notice_severity() {
        assert_eq!(notice_kind("warning"), ToastKind::Warn);
        assert_eq!(notice_kind("error"), ToastKind::Error);
        assert_eq!(notice_kind("success"), ToastKind::Success);
        assert_eq!(notice_kind("info"), ToastKind::Info);
        assert_ne!(alert_tint(ToastKind::Info), alert_tint(ToastKind::Error));
    }
}
