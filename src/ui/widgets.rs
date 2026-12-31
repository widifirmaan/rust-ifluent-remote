//! Widgets painted into the stage or the full window: the glass rail, notices,
//! toasts, clipboard progress card and the settings panel. Layout follows the
//! reference UI rules in design pixels.

use std::time::Instant;

use tiny_skia::{Color, Pixmap};

use super::icons;
use super::paint::{self, rect_ltrb, Ctx};
use super::render::{
    hit_px, local_hit, CursorKind, Geo, Hit, HitAction, Renderer, SettingsRowKind, BLUE, INK,
    LABEL,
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
        let rail_x = if landscape { 2292.0 } else { 1020.0 };
        // The rail hangs from the top of the device stage instead of the
        // bottom, so the groups line up with the phone's top edge.
        let mut y = geo.stage_y;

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
                    symbol: "minimize",
                    action: HitAction::Minimize,
                    enabled: true,
                    alpha: 1.0,
                    flash: false,
                },
                RailItem {
                    symbol: "close",
                    action: HitAction::WizardClose,
                    enabled: true,
                    alpha: 1.0,
                    flash: false,
                },
            ]);
        } else {
            groups.push(vec![
                RailItem {
                    symbol: "minimize",
                    action: HitAction::Minimize,
                    enabled: true,
                    alpha: 1.0,
                    flash: false,
                },
                RailItem {
                    symbol: "close",
                    action: HitAction::Close,
                    enabled: true,
                    alpha: 1.0,
                    flash: false,
                },
            ]);
            let flash_id = state.flash_button.as_ref().map(|(id, _)| id.as_str());
            let mut home = vec![RailItem {
                symbol: "unlock",
                action: HitAction::Unlock,
                enabled: state.connected,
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
                    enabled: state.connected,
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
            groups.push(vec![
                RailItem {
                    symbol: "clip",
                    action: HitAction::ClipToggle,
                    enabled: true,
                    alpha: if state.clipboard_enabled { 1.0 } else { 0.42 },
                    flash: false,
                },
                RailItem {
                    symbol: "settings",
                    action: HitAction::SettingsToggle,
                    enabled: true,
                    alpha: 1.0,
                    flash: false,
                },
            ]);
        }

        for group in &groups {
            if group.is_empty() {
                continue;
            }
            // `padding: 10px` + 1.5px border around 88px buttons.
            let gh = group.len() as f32 * 88.0 + 23.0;
            let gr = ctx.r(rail_x, y, 104.0, gh);
            let grad = gh * s / 2.0;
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
            paint::inner_top_highlight(pix, gr, grad, 2.0 * s, Color::from_rgba8(255, 255, 255, 140));
            paint::inner_bottom_highlight(pix, gr, grad, 2.0 * s, Color::from_rgba8(255, 255, 255, 56));
            paint::stroke_rr(pix, gr, grad, Color::from_rgba8(255, 255, 255, 128), 1.5 * s);

            for (i, item) in group.iter().enumerate() {
                let bx = rail_x + 10.0;
                let by = y + 11.5 + i as f32 * 88.0;
                let br = ctx.r(bx, by, 84.0, 88.0);
                let hot = item.enabled && self.hovered(br);
                if item.flash || hot {
                    let bg = if item.flash {
                        Color::from_rgba8(0, 122, 255, 82)
                    } else {
                        Color::from_rgba8(255, 255, 255, 77)
                    };
                    paint::fill_rr(pix, br, 42.0 * s, bg);
                }
                let a = item.alpha * if item.enabled { 1.0 } else { 0.36 };
                let ink = Color::from_rgba8(17, 17, 17, (255.0 * a.clamp(0.0, 1.0)).round() as u8);
                icons::draw(
                    pix,
                    item.symbol,
                    ctx.x(bx + 25.0),
                    ctx.y(by + 27.0),
                    34.0 * s,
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
                hits.push(hit_px(ctx, bx, by, 84.0, 88.0, action, cursor));
            }
            y += gh + 24.0;
        }
    }

    pub(super) fn draw_notice(
        &mut self,
        pix: &mut Pixmap,
        geo: &Geo,
        state: &UiState,
        now: Instant,
    ) {
        let Some(n) = &state.notice else {
            return;
        };
        let ctx = geo.ctx;
        let s = ctx.s;
        let spec = TextSpec::single(n.message.clone(), 24.0 * s, 400, LABEL, 34.8 * s)
            .wrap(504.0 * s);
        let (tw, th) = self.text.measure(&spec);
        let w = tw / s + 56.0 + 2.0;
        let h = th / s + 40.0 + 2.0;
        let x = geo.stage_x + 24.0;
        let created = n.expires.checked_sub(NOTICE_LIFETIME).unwrap_or(n.expires);
        let t = (now.saturating_duration_since(created).as_secs_f32() / 0.30).clamp(0.0, 1.0);
        let e = paint::ease_out(t);
        let dy = 14.0 * (1.0 - e);
        let a = e;
        let r = ctx.r(x, 1920.0 - 32.0 - h + dy, w, h);
        let radius = 30.0 * s;
        paint::fill_rr(
            pix,
            r,
            radius,
            Color::from_rgba8(22, 23, 26, (219.0 * a).round() as u8),
        );
        let border = match n.kind {
            "warning" | "warn" => Color::from_rgba8(255, 159, 10, (140.0 * a).round() as u8),
            "error" => Color::from_rgba8(255, 69, 58, (153.0 * a).round() as u8),
            _ => Color::from_rgba8(255, 255, 255, (56.0 * a).round() as u8),
        };
        paint::stroke_rr(pix, r, radius, border, 1.0 * s);
        paint::inner_top_highlight(
            pix,
            r,
            radius,
            1.0 * s,
            Color::from_rgba8(255, 255, 255, (51.0 * a).round() as u8),
        );
        self.text.draw(pix, &spec, r.left() + 28.0 * s, r.top() + 21.0 * s);
    }

    pub(super) fn draw_toasts(
        &mut self,
        pix: &mut Pixmap,
        geo: &Geo,
        state: &UiState,
        now: Instant,
    ) {
        if state.toasts.is_empty() {
            return;
        }
        let ctx = geo.ctx;
        let s = ctx.s;
        struct Entry {
            spec: TextSpec,
            w: f32,
            h: f32,
            kind: ToastKind,
            age: f32,
        }
        let mut entries: Vec<Entry> = Vec::new();
        for t in &state.toasts {
            let spec = TextSpec::single(t.message.clone(), 24.0 * s, 400, LABEL, 34.8 * s)
                .wrap(504.0 * s);
            let (tw, th) = self.text.measure(&spec);
            entries.push(Entry {
                spec,
                w: tw / s + 58.0,
                h: th / s + 42.0,
                kind: t.kind,
                age: now.saturating_duration_since(t.created).as_secs_f32(),
            });
        }
        let gap = 14.0f32;
        let total: f32 = entries.iter().map(|e| e.h).sum::<f32>()
            + gap * (entries.len() as f32 - 1.0);
        let right = geo.stage_x + geo.stage_w - 24.0;
        let mut y = 1920.0 - 40.0 - total;
        let life = TOAST_LIFETIME.as_secs_f32();
        let fade = TOAST_FADE.as_secs_f32();
        for t in &entries {
            let entry = (t.age / 0.32).clamp(0.0, 1.0);
            let exit = ((t.age - life) / fade).clamp(0.0, 1.0);
            let a = paint::ease_out(entry) * (1.0 - exit);
            let rise = 14.0 * (1.0 - paint::ease_out(entry)) + 12.0 * exit;
            let r = ctx.r(right - t.w, y + rise, t.w, t.h);
            let radius = 32.0 * s;
            paint::fill_rr(
                pix,
                r,
                radius,
                Color::from_rgba8(22, 23, 26, (224.0 * a).round() as u8),
            );
            let border = match t.kind {
                ToastKind::Warn => Color::from_rgba8(255, 159, 10, (140.0 * a).round() as u8),
                ToastKind::Error => Color::from_rgba8(255, 69, 58, (153.0 * a).round() as u8),
                ToastKind::Success => Color::from_rgba8(48, 209, 88, (140.0 * a).round() as u8),
                ToastKind::Info => Color::from_rgba8(255, 255, 255, (56.0 * a).round() as u8),
            };
            paint::stroke_rr(pix, r, radius, border, 1.0 * s);
            paint::inner_top_highlight(
                pix,
                r,
                radius,
                1.0 * s,
                Color::from_rgba8(255, 255, 255, (56.0 * a).round() as u8),
            );
            self.text.draw(pix, &t.spec, r.left() + 28.0 * s, r.top() + 21.0 * s);
            y += t.h + gap;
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
        let s = lctx.s;
        let t = (now.saturating_duration_since(self.settings_start).as_secs_f32() / 0.30).clamp(0.0, 1.0);
        let e = paint::ease_out(t);
        let dy = 16.0 * (1.0 - e);
        let a = e;
        let pw = 722.0f32;
        let ph = 933.0f32;
        let px = geo.stage_w / 2.0 - 361.0;
        let py = 272.0f32.min(((geo.stage_h - 938.0) / 2.0).max(20.0)) + dy;
        let panel = lctx.r(px, py, pw, ph);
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
        hits.push(local_hit(origin, s, px, py, pw, ph, HitAction::Block, CursorKind::Arrow));

        let inner_x = px + 54.0;
        let inner_w = 614.0;
        let mut y = py + 54.0;
        let title = TextSpec::single("Pengaturan", 44.0 * s, 700, with_alpha([15, 15, 18, 255], a), 48.0 * s);
        self.text.draw(pix, &title, lctx.x(inner_x), lctx.y(y));
        y += 48.0 + 24.0;

        let device = state.device_name().to_string();
        let conn = state.connection_label();
        let idle = idle_timeout_label(state.settings.idle_seconds);
        let rows: [(Option<SettingsRowKind>, String, String); 6] = [
            (Some(SettingsRowKind::Repair), device, "Re-pair".into()),
            (Some(SettingsRowKind::Tailscale), "Tailscale".into(), "Ganti".into()),
            (Some(SettingsRowKind::Pin), "PIN".into(), "Ubah".into()),
            (Some(SettingsRowKind::Password), "Password".into(), "Ubah".into()),
            (Some(SettingsRowKind::IdleTimeout), "Hentikan layar".into(), idle),
            (None, "Koneksi".into(), conn),
        ];
        for (i, (kind, label, action)) in rows.iter().enumerate() {
            let ry = y + i as f32 * 106.0;
            let r = lctx.r(inner_x, ry, inner_w, 86.0);
            let rw = rect_ltrb(
                r.left() + origin.0,
                r.top() + origin.1,
                r.right() + origin.0,
                r.bottom() + origin.1,
            );
            let hot = kind.is_some() && self.hovered(rw);
            let bg: [u8; 4] = if hot { [250, 250, 252, 255] } else { [255, 255, 255, 255] };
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
            let act_spec = TextSpec::single(action.clone(), 28.0 * s, 600, with_alpha(BLUE, a), 36.0 * s);
            let (aw, ah) = self.measure(&act_spec);
            let max_label = ((inner_w - 64.0) * s - aw - 20.0 * s).max(0.0);
            let text = self.text.fit_single_line(label, 28.0 * s, 500, with_alpha(INK, a), 36.0 * s, max_label);
            let lab_spec = TextSpec::single(text, 28.0 * s, 500, with_alpha(INK, a), 36.0 * s);
            let (_, lh) = self.measure(&lab_spec);
            self.text.draw(pix, &lab_spec, r.left() + 32.0 * s, r.top() + (r.height() - lh) / 2.0);
            self.text.draw(
                pix,
                &act_spec,
                r.right() - 32.0 * s - aw,
                r.top() + (r.height() - ah) / 2.0,
            );
            if let Some(kind) = kind {
                hits.push(local_hit(
                    origin,
                    s,
                    inner_x,
                    ry,
                    inner_w,
                    86.0,
                    HitAction::SettingsRow(*kind),
                    CursorKind::Hand,
                ));
            }
        }

        // pill: 6 rows (86px, gap 20) + 41px panel-rows margin before the CTA.
        let pill_y = y + 616.0 + 41.0;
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
        let label = TextSpec::single("Selesai", 30.0 * s, 600, with_alpha([255, 255, 255, 255], a), 36.0 * s);
        let (tw, th) = self.measure(&label);
        self.text.draw(pix, &label, pill.left() + (pill.width() - tw) / 2.0, pill.top() + (pill.height() - th) / 2.0);
        hits.push(local_hit(
            origin,
            s,
            inner_x,
            pill_y,
            inner_w,
            96.0,
            HitAction::SettingsClose,
            CursorKind::Hand,
        ));
    }
}
