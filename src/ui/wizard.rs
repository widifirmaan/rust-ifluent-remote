//! First-run wizard (phone backdrop, scrolling glass card, panes 1–4) and the
//! cable-plugged modal. Layout follows the reference CSS in design pixels.

use std::time::Instant;

use tiny_skia::{Color, LineCap, Pixmap, PixmapPaint, Transform};

use super::icons;
use super::paint::{self, rect_ltrb};
use super::render::{
    clip_hits_to_stage, local_hit, CursorKind, Geo, Hit, HitAction, Renderer, BLUE, INK, INK2,
};
use super::state::{ConfirmKind, FocusField, ProgressBox, UiState};
use super::text::{Span, TextEngine, TextSpec};
use super::widgets::with_alpha;

const CARD_W: f32 = 722.0;
const CARD_PAD_X: f32 = 54.0;
const CARD_PAD_TOP: f32 = 64.0;
const CARD_PAD_BOT: f32 = 50.0;
const CARD_RADIUS: f32 = 65.0;
/// Minimum clearance between the card and the phone screen edge.
const CARD_INSET: f32 = 32.0;
const CARD_INSET_Y: f32 = 56.0;
/// Rounded-square glass tile that opens each onboarding step.
const HERO_TILE: f32 = 84.0;
const HERO_TILE_RADIUS: f32 = 25.0;
const HERO_EYEBROW_TOP: f32 = HERO_TILE + 24.0;
const HERO_EYEBROW_LINE: f32 = 28.0;
const HERO_TITLE_TOP: f32 = HERO_EYEBROW_TOP + HERO_EYEBROW_LINE + 4.0;
const HERO_LEAD_GAP: f32 = 8.0;
const HERO_BOTTOM: f32 = 26.0;
const ROW_RADIUS: f32 = 28.0;

const TITLE_INK: [u8; 4] = [16, 16, 19, 255];
const HINT_INK: [u8; 4] = [107, 107, 118, 255];
const ERR_TEXT: [u8; 4] = [168, 32, 26, 255];
const OK_TEXT: [u8; 4] = [28, 107, 50, 255];
const MSG_INK: [u8; 4] = [91, 91, 102, 255];

enum Trailing {
    Action(String),
    Input {
        field: FocusField,
        text: String,
        placeholder: String,
        masked: bool,
    },
}

struct RowOp {
    label: String,
    trailing: Trailing,
    action: Option<HitAction>,
}

struct PillOp {
    label: String,
    action: HitAction,
    enabled: bool,
    secondary: bool,
    height: f32,
    font: f32,
}

struct LinkOp {
    label: String,
    action: HitAction,
    width: f32,
}

/// Glass onboarding header for a wizard pane: glyph tile, eyebrow, large
/// title and a supporting lead, following the iOS 27 setup-assistant rhythm.
struct HeroOp {
    icon: &'static str,
    tint: [u8; 3],
    eyebrow: String,
    title: TextSpec,
    lead: TextSpec,
    title_y: f32,
    lead_y: f32,
}

/// Static copy and accent for one wizard step. `segments` is how many of the
/// three progress bars are filled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StepHeader {
    icon: &'static str,
    tint: [u8; 3],
    eyebrow: &'static str,
    title: &'static str,
    lead: &'static str,
    segments: usize,
}

fn step_header(step: u8) -> StepHeader {
    match step {
        1 => StepHeader {
            icon: "cable",
            tint: [0, 116, 240],
            eyebrow: "LANGKAH 1 DARI 3",
            title: "Hubungkan iPhone",
            lead: "Colokkan iPhone lewat kabel USB, lalu pilih perangkat di bawah untuk memulai pairing.",
            segments: 1,
        },
        2 => StepHeader {
            icon: "settings",
            tint: [86, 80, 214],
            eyebrow: "PERSIAPAN",
            title: "Aktifkan Developer Mode",
            lead: "Developer Mode dibutuhkan agar layanan remote bisa berjalan di iPhone. Ikuti langkah berikut di perangkat.",
            segments: 1,
        },
        3 => StepHeader {
            icon: "globe",
            tint: [0, 148, 170],
            eyebrow: "LANGKAH 2 DARI 3",
            title: "Pilih device Tailscale",
            lead: "Tailscale menjadi jalur cadangan saat iPhone tidak berada di Wi-Fi yang sama. Pilih perangkat atau isi IP manual.",
            segments: 2,
        },
        _ => StepHeader {
            icon: "unlock",
            tint: [30, 160, 78],
            eyebrow: "LANGKAH 3 DARI 3",
            title: "Auto unlock",
            lead: "Satu kolom untuk PIN 4–8 digit atau password penuh iPhone. Kosongkan bila tidak ingin menyimpan kredensial. Nilai disimpan terenkripsi hanya di PC ini dan dipakai untuk membuka kunci otomatis saat sesi dimulai.",
            segments: 3,
        },
    }
}

/// Blends a tint toward white (`amount > 0`) or toward black (`amount < 0`).
fn shade(tint: [u8; 3], amount: f32) -> [u8; 3] {
    let blend = |c: u8| -> u8 {
        let v = c as f32;
        if amount >= 0.0 {
            (v + (255.0 - v) * amount).round().clamp(0.0, 255.0) as u8
        } else {
            (v * (1.0 + amount)).round().clamp(0.0, 255.0) as u8
        }
    };
    [blend(tint[0]), blend(tint[1]), blend(tint[2])]
}

enum Op {
    Segs { y: f32, active: usize },
    Hero { y: f32, hero: Box<HeroOp> },
    Text { spec: TextSpec, x: f32, y: f32 },
    Marker { text: String, y: f32 },
    Row { y: f32, row: RowOp },
    Status { y: f32, h: f32, stage: String, msg: String, cancel: Option<(String, HitAction, f32)> },
    Banner { y: f32, h: f32, text: String, ok: bool },
    Pill { y: f32, pill: PillOp },
    Link { y: f32, link: LinkOp },
}

struct Builder<'a> {
    r: &'a mut Renderer,
    s: f32,
    width: f32,
    ops: Vec<Op>,
    y: f32,
}

impl<'a> Builder<'a> {
    fn new(r: &'a mut Renderer, s: f32, width: f32) -> Self {
        Self { r, s, width, ops: Vec::new(), y: 0.0 }
    }

    fn gap(&mut self, g: f32) {
        self.y += g;
    }

    fn segs(&mut self, active: usize) {
        self.ops.push(Op::Segs { y: self.y, active });
        self.y += 10.0 + 30.0;
    }

    fn hero(
        &mut self,
        icon: &'static str,
        tint: [u8; 3],
        eyebrow: &str,
        title: &str,
        lead: &str,
    ) {
        let s = self.s;
        let title_spec =
            TextSpec::single(title, 44.0 * s, 700, TITLE_INK, 50.0 * s).wrap(self.width * s);
        let (_, title_h) = self.r.measure(&title_spec);
        let title_h = title_h / s;
        let lead_spec =
            TextSpec::single(lead, 24.0 * s, 450, INK2, 34.0 * s).wrap(self.width * s);
        let (_, lead_h) = self.r.measure(&lead_spec);
        let lead_h = lead_h / s;
        let title_y = HERO_TITLE_TOP;
        let lead_y = title_y + title_h + HERO_LEAD_GAP;
        let height = lead_y + lead_h + HERO_BOTTOM;
        self.ops.push(Op::Hero {
            y: self.y,
            hero: Box::new(HeroOp {
                icon,
                tint,
                eyebrow: eyebrow.to_string(),
                title: title_spec,
                lead: lead_spec,
                title_y,
                lead_y,
            }),
        });
        self.y += height;
    }

    fn para(&mut self, spec: TextSpec, x: f32) {
        let (_, mh) = self.r.measure(&spec);
        let hd = mh / self.s;
        self.ops.push(Op::Text { spec, x, y: self.y });
        self.y += hd;
    }

    fn hint(&mut self, text: &str) {
        let spec = TextSpec::single(text, 24.0 * self.s, 450, HINT_INK, 34.08 * self.s).wrap(self.width * self.s);
        self.para(spec, 0.0);
    }

    fn instructions(&mut self, items: &[TextSpec]) {
        let indent = 34.0;
        let wrap = (self.width - indent) * self.s;
        for (i, spec) in items.iter().enumerate() {
            if i > 0 {
                self.y += 12.0;
            }
            let spec = TextSpec { max_width: Some(wrap), ..(*spec).clone() };
            let (_, h) = self.r.measure(&spec);
            let hd = h / self.s;
            self.ops.push(Op::Marker { text: format!("{}.", i + 1), y: self.y });
            self.ops.push(Op::Text { spec, x: indent, y: self.y });
            self.y += hd;
        }
    }

    fn row(&mut self, row: RowOp) {
        self.ops.push(Op::Row { y: self.y, row });
        self.y += 86.0;
    }

    fn status(&mut self, p: &ProgressBox, cancel: Option<(&str, HitAction)>) {
        let s = self.s;
        let cancel_w = cancel.as_ref().map(|(label, _)| {
            let spec = TextSpec::single(*label, 24.0 * s, 500, BLUE, 32.0 * s);
            self.r.measure(&spec).0 / s + 12.0
        });
        let reserved = cancel_w.map(|w| w + 18.0).unwrap_or(0.0);
        let text_w = self.width - 24.0 - 32.0 - 18.0 - 24.0 - reserved;
        let stage = if p.stage.is_empty() { "Memproses…".to_string() } else { p.stage.clone() };
        let stage_spec = TextSpec::single(stage.clone(), 26.0 * s, 650, INK, 32.5 * s).wrap(text_w * s);
        let (_, sh) = self.r.measure(&stage_spec);
        let mut th = sh / s;
        let msg = p.message.clone();
        if !msg.is_empty() {
            let msg_spec = TextSpec::single(msg.clone(), 22.0 * s, 450, MSG_INK, 29.7 * s).wrap(text_w * s);
            let (_, mh) = self.r.measure(&msg_spec);
            th += 4.0 + mh / s;
        }
        let h = th.max(32.0) + 44.0 + 3.0;
        self.ops.push(Op::Status {
            y: self.y,
            h,
            stage,
            msg,
            cancel: cancel.map(|(l, a)| (l.to_string(), a, cancel_w.unwrap_or(0.0))),
        });
        self.y += h;
    }

    fn banner(&mut self, text: &str, ok: bool) {
        let s = self.s;
        let color = if ok { OK_TEXT } else { ERR_TEXT };
        let spec = TextSpec::single(text, 22.0 * s, 450, color, 31.9 * s).wrap((self.width - 47.0) * s);
        let (_, h) = self.r.measure(&spec);
        let hd = h / s + 36.0 + 3.0;
        self.ops.push(Op::Banner { y: self.y, h: hd, text: text.to_string(), ok });
        self.y += hd;
    }

    fn pill(&mut self, label: &str, action: HitAction, enabled: bool, secondary: bool, height: f32, font: f32) {
        self.ops.push(Op::Pill {
            y: self.y,
            pill: PillOp { label: label.to_string(), action, enabled, secondary, height, font },
        });
        self.y += height;
    }

    fn link(&mut self, label: &str, action: HitAction) {
        let s = self.s;
        let spec = TextSpec::single(label, 28.0 * s, 500, BLUE, 40.0 * s);
        let (w, _) = self.r.measure(&spec);
        let wd = w / s + 28.0;
        self.ops.push(Op::Link { y: self.y, link: LinkOp { label: label.to_string(), action, width: wd } });
        self.y += 40.0;
    }

    fn finish(self) -> (Vec<Op>, f32) {
        (self.ops, self.y)
    }
}

fn rich(parts: &[(&str, bool)], s: f32) -> TextSpec {
    let spans = parts
        .iter()
        .map(|(text, bold)| {
            if *bold {
                Span::new(*text, 650, [17, 17, 20, 255])
            } else {
                Span::new(*text, 450, [38, 38, 44, 255])
            }
        })
        .collect();
    TextSpec::rich(spans, 24.0 * s, 36.0 * s)
}

fn action_row(label: &str, trailing: &str, action: HitAction) -> RowOp {
    RowOp {
        label: label.to_string(),
        trailing: Trailing::Action(trailing.to_string()),
        action: Some(action),
    }
}

fn input_row(label: &str, field: FocusField, text: &str, placeholder: &str, masked: bool) -> RowOp {
    RowOp {
        label: label.to_string(),
        trailing: Trailing::Input {
            field,
            text: text.to_string(),
            placeholder: placeholder.to_string(),
            masked,
        },
        action: None,
    }
}

/// Masks a secret without shaping one bullet per character: a pasted 4096-char
/// value renders as 18 dots just like the settings panel.
fn masked_input(text: &str) -> String {
    "•".repeat(text.chars().count().min(18))
}

/// Fits an input row's label and value/placeholder into the row width in
/// pixels. The label keeps its natural width first; the value gets whatever
/// remains instead of the label being squeezed by a long placeholder.
fn fit_input_row(
    text: &mut TextEngine,
    label: &str,
    raw_value: &str,
    placeholder: &str,
    masked: bool,
    row_width: f32,
    s: f32,
) -> (String, String, [u8; 4]) {
    let inner_w = row_width - 64.0 * s;
    let label_max = (inner_w - 120.0 * s - 20.0 * s).max(0.0);
    let label = text.fit_single_line(label, 28.0 * s, 500, INK, 36.0 * s, label_max);
    let label_spec = TextSpec::single(label.clone(), 28.0 * s, 500, INK, 36.0 * s);
    let (label_w, _) = text.measure(&label_spec);
    let max_input_w = (inner_w - label_w - 20.0 * s).max(0.0);
    let (shown, color) = if raw_value.is_empty() {
        (placeholder.to_string(), [17, 17, 20, 82])
    } else if masked {
        (masked_input(raw_value), INK)
    } else {
        (raw_value.to_string(), INK)
    };
    let shown = text.fit_single_line(&shown, 28.0 * s, 500, color, 36.0 * s, max_input_w);
    (label, shown, color)
}

impl Renderer {
    fn layout_wizard(&mut self, state: &UiState, s: f32, content_w: f32) -> (Vec<Op>, f32) {
        let mut b = Builder::new(self, s, content_w);
        let h = step_header(state.wizard_step);
        b.segs(h.segments);
        b.gap(18.0);
        b.hero(h.icon, h.tint, h.eyebrow, h.title, h.lead);
        match state.wizard_step {
            1 => {
                for (i, d) in state.usb_devices.iter().enumerate() {
                    if i > 0 {
                        b.gap(20.0);
                    }
                    let selected = state.selected_usb.as_deref() == Some(d.udid.as_str());
                    let label = if d.name.is_empty() { "iPhone" } else { d.name.as_str() };
                    b.row(action_row(
                        label,
                        if selected { "USB" } else { "Pilih" },
                        HitAction::UsbDevice(i),
                    ));
                }
                let extras = state.usb_force_extras || state.usb_devices.is_empty();
                if extras {
                    b.gap(20.0);
                    b.hint(&state.usb_hint);
                }
                if let Some(p) = &state.pair_progress {
                    b.gap(24.0);
                    b.status(p, Some(("Batal", HitAction::CancelPair)));
                }
                if let Some(e) = &state.pair_error {
                    b.gap(24.0);
                    b.banner(e, false);
                }
                b.gap(40.0);
                let label = if state.pair_running { "Memasangkan…" } else { "Pair iPhone" };
                let enabled = state.selected_usb.is_some() && !state.pair_running;
                b.pill(label, HitAction::Pair, enabled, false, 96.0, 30.0);
            }
            2 => {
                let guide = state.developer_guide_visible();
                let items = [
                    rich(
                        &[
                            ("Di iPhone: buka ", false),
                            ("Settings", true),
                            (" > ", false),
                            ("Privacy & Security", true),
                            (" > ", false),
                            ("Developer Mode", true),
                            (".", false),
                        ],
                        s,
                    ),
                    rich(
                        &[
                            ("Nyalakan toggle ", false),
                            ("Developer Mode", true),
                            (", lalu tekan ", false),
                            ("Restart", true),
                            (".", false),
                        ],
                        s,
                    ),
                    rich(
                        &[
                            ("Setelah iPhone menyala, buka kunci layar, tekan ", false),
                            ("Turn On", true),
                            (", lalu masukkan kode sandi.", false),
                        ],
                        s,
                    ),
                    rich(
                        &[
                            ("Biarkan kabel USB terpasang dan layar terbuka, lalu tekan ", false),
                            ("Periksa & siapkan iPhone", true),
                            (".", false),
                        ],
                        s,
                    ),
                ];
                if guide {
                    b.instructions(&items);
                }
                if state.prepare_running {
                    b.gap(24.0);
                    let p = ProgressBox { stage: "Menyiapkan iPhone".into(), message: state.prepare_msg.clone() };
                    b.status(&p, None);
                }
                if !state.wizard_ready && !state.prepare_running && !state.prepare_error.is_empty() {
                    b.gap(24.0);
                    b.banner(&state.prepare_error, false);
                }
                if state.wizard_ready {
                    b.gap(24.0);
                    b.banner(
                        "iPhone siap: Developer Mode aktif, Developer Disk Image terpasang, dan layanan remote tersedia.",
                        true,
                    );
                    b.gap(40.0);
                    b.pill("Lanjut ke Tailscale", HitAction::ToTailscale, true, false, 96.0, 30.0);
                } else {
                    b.gap(40.0);
                    let enabled = !state.prepare_running && !state.pair_running;
                    b.pill("Periksa & siapkan iPhone", HitAction::CheckDevice, enabled, false, 96.0, 30.0);
                }
                b.gap(22.0);
                b.link("Pasangkan ulang", HitAction::RepairAgain);
            }
            3 => {
                for (i, d) in state.ts_devices.iter().enumerate() {
                    if i > 0 {
                        b.gap(20.0);
                    }
                    let selected = state.selected_ts.as_deref() == Some(d.key().as_str());
                    b.row(action_row(
                        &d.short_label(),
                        if selected { "Dipilih" } else { "Pilih" },
                        HitAction::TsDevice(i),
                    ));
                }
                // Manual IP is always reachable, including while Tailscale is
                // logged out or the peer list is still scanning.
                b.gap(20.0);
                b.hint(&state.ts_hint);
                b.row(input_row("IP manual", FocusField::TsIp, &state.ts_ip, "100.x.y.z", false));
                if let Some(e) = &state.ts_error {
                    b.gap(24.0);
                    b.banner(e, false);
                }
                b.gap(40.0);
                b.pill("Lanjut", HitAction::ToCreds, true, false, 96.0, 30.0);
                b.gap(22.0);
                b.link("Kembali", HitAction::BackStep2);
            }
            _ => {
                b.row(input_row(
                    "PIN / Password",
                    FocusField::Cred,
                    &state.wizard_secret,
                    "4–8 digit / password",
                    true,
                ));
                if let Some(e) = &state.cred_error {
                    b.gap(24.0);
                    b.banner(e, false);
                }
                b.gap(40.0);
                b.pill("Selesai", HitAction::Finish, true, false, 96.0, 30.0);
                b.gap(22.0);
                b.link("Kembali", HitAction::BackStep3);
            }
        }
        b.finish()
    }

    pub(super) fn draw_wizard(
        &mut self,
        pix: &mut Pixmap,
        state: &mut UiState,
        geo: &Geo,
        now: Instant,
        hits: &mut Vec<Hit>,
    ) -> f32 {
        let ctx = geo.ctx;
        let s = ctx.s;
        let px = geo.stage_px();
        let sw = px.w;
        let sh = px.h;
        let Some(mut stage_pix) = Pixmap::new(sw, sh) else {
            return 0.0;
        };
        let stage_hit_start = hits.len();
        let lctx = paint::Ctx { s, tx: 0.0, ty: 0.0 };

        // Phone backdrop where the device stage sits. The card, its halo and
        // scrollbar are painted in stage space so the rounded screen clips
        // them instead of leaking onto the transparent window.
        let phone = rect_ltrb(0.0, 0.0, sw as f32, sh as f32);
        let phone_r = geo.stage_radius(&px);
        paint::fill_rr_anglegrad(
            &mut stage_pix,
            phone,
            phone_r,
            160.0,
            &[
                (0.0, [44, 44, 58, 255]),
                (0.45, [38, 38, 50, 255]),
                (1.0, [36, 36, 47, 255]),
            ],
        );
        paint::inner_top_highlight(&mut stage_pix, phone, phone_r, 1.5 * s, Color::from_rgba8(255, 255, 255, 20));
        hits.push(Hit {
            rect: px.hit(),
            action: HitAction::Block,
            cursor: CursorKind::Arrow,
        });

        // The card lives inside the phone screen: it never exceeds the stage
        // width and floats centered on both axes within the display.
        let card_w = CARD_W.min(geo.stage_w - 2.0 * CARD_INSET).max(200.0);
        let content_w = card_w - 2.0 * CARD_PAD_X;
        let (ops, content_y) = self.layout_wizard(state, s, content_w);
        let content_h = CARD_PAD_TOP + content_y + CARD_PAD_BOT;
        let max_card_h = (geo.stage_h - 2.0 * CARD_INSET_Y).max(160.0);
        let card_h = content_h.min(max_card_h);
        let scroll_max = (content_h - card_h).max(0.0);
        let scroll = state.wizard_scroll.clamp(0.0, scroll_max);
        state.wizard_scroll = scroll;

        let t = (now.saturating_duration_since(self.wiz_start).as_secs_f32() / 0.30).clamp(0.0, 1.0);
        let e = paint::ease_out(t);
        let dy = 16.0 * (1.0 - e);
        let card_x = (geo.stage_w - card_w) / 2.0;
        let card_y = (geo.stage_h - card_h) / 2.0 + dy;
        let card_rect = lctx.r(card_x, card_y, card_w, card_h);
        let radius_px = lctx.l(CARD_RADIUS);
        let header = step_header(state.wizard_step);

        // Soft accent halo behind the frosted card, tinted per step.
        paint::glow_rr(
            &mut stage_pix,
            card_rect,
            radius_px,
            56.0 * s,
            Color::from_rgba8(header.tint[0], header.tint[1], header.tint[2], 140),
        );
        paint::shadow_rr(
            &mut stage_pix,
            card_rect,
            radius_px,
            64.0 * s,
            26.0 * s,
            Color::from_rgba8(0, 0, 0, 102),
        );
        let origin = (lctx.x(card_x), lctx.y(card_y));
        let card_hit_origin = (px.x as f32 + origin.0, px.y as f32 + origin.1);
        hits.push(Hit {
            rect: [card_hit_origin.0, card_hit_origin.1, card_rect.width(), card_rect.height()],
            action: HitAction::Block,
            cursor: CursorKind::Arrow,
        });

        let cw = (card_w * s).round().max(1.0) as u32;
        let ch = (card_h * s).round().max(1.0) as u32;
        if let Some(mut card) = Pixmap::new(cw, ch) {
            let full = rect_ltrb(0.0, 0.0, cw as f32, ch as f32);
            paint::fill_rr_vgrad(
                &mut card,
                full,
                radius_px,
                &[
                    (0.0, [246, 246, 250, 255]),
                    (0.035, [232, 232, 238, 255]),
                    (1.0, [222, 222, 230, 255]),
                ],
            );
            self.replay_ops(
                &mut card,
                &ops,
                s,
                (CARD_PAD_X, CARD_PAD_TOP - scroll),
                card_hit_origin,
                (CARD_PAD_X, CARD_PAD_TOP - scroll),
                (0.0, card_h),
                state,
                now,
                hits,
            );
            if let Some(mask) = paint::rr_mask(cw, ch, 0.0, 0.0, cw as f32, ch as f32, radius_px) {
                card.apply_mask(&mask);
            }
            let pp = PixmapPaint { opacity: e, ..Default::default() };
            stage_pix.draw_pixmap(origin.0.round() as i32, origin.1.round() as i32, card.as_ref(), &pp, Transform::identity(), None);
        }
        paint::inner_top_highlight(&mut stage_pix, card_rect, radius_px, 1.5 * s, Color::from_rgba8(255, 255, 255, (217.0 * e).round() as u8));
        paint::stroke_rr(&mut stage_pix, card_rect, radius_px, Color::from_rgba8(255, 255, 255, (115.0 * e).round() as u8), 1.5 * s);

        // Thin scrollbar thumb when the pane overflows the card.
        if scroll_max > 0.0 {
            let frac = (card_h / content_h).clamp(0.0, 1.0);
            let thumb_h = (card_h * frac).max(48.0);
            let thumb_y = card_y + (scroll / scroll_max) * (card_h - thumb_h);
            let thumb = lctx.r(card_x + card_w - 13.0, thumb_y + 6.0, 6.0, (thumb_h - 12.0).max(8.0));
            paint::fill_rr(&mut stage_pix, thumb, 3.0 * s, Color::from_rgba8(0, 0, 0, (41.0 * e).round() as u8));
        }
        if !state.cable_modal_open {
            self.draw_alerts(&mut stage_pix, lctx, geo, state, now);
        }

        if let Some(mask) = paint::rr_mask(sw, sh, 0.0, 0.0, sw as f32, sh as f32, geo.stage_radius(&px)) {
            stage_pix.apply_mask(&mask);
        }
        pix.draw_pixmap(
            px.x,
            px.y,
            stage_pix.as_ref(),
            &PixmapPaint::default(),
            Transform::identity(),
            None,
        );
        clip_hits_to_stage(&mut hits[stage_hit_start..], px.hit());
        self.draw_rail(pix, geo, state, hits, true);
        scroll_max
    }

    pub(super) fn draw_cable(
        &mut self,
        pix: &mut Pixmap,
        state: &UiState,
        geo: &Geo,
        now: Instant,
        hits: &mut Vec<Hit>,
    ) {
        let ctx = geo.ctx;
        let s = ctx.s;
        let px_stage = geo.stage_px();
        let sw = px_stage.w;
        let sh = px_stage.h;
        let Some(mut modal) = Pixmap::new(sw, sh) else {
            return;
        };
        let t = (now.saturating_duration_since(self.cable_start).as_secs_f32() / 0.20).clamp(0.0, 1.0);
        let fade = paint::ease_out(t);
        let full = rect_ltrb(0.0, 0.0, sw as f32, sh as f32);
        let scrim = paint::solid_paint(Color::from_rgba8(8, 9, 14, (128.0 * fade).round() as u8));
        modal.fill_rect(full, &scrim, Transform::identity(), None);

        let card_w = 620.0f32.min(geo.stage_w - 80.0);
        let content_w = card_w - 108.0;
        let (ops, content_y) = {
            let mut b = Builder::new(self, s, content_w);
            b.hero(
                "cable",
                [0, 116, 240],
                "KABEL USB TERDETEKSI",
                "iPhone terhubung lewat kabel",
                &state.cable_lead,
            );
            b.gap(22.0);
            b.pill("Lanjut via kabel", HitAction::CableUsb, true, false, 84.0, 28.0);
            b.gap(22.0);
            b.pill("Re-pair", HitAction::CableRepair, true, true, 84.0, 28.0);
            b.finish()
        };
        let pad_x = 54.0;
        let pad_top = 48.0;
        let pad_bot = 54.0;
        let card_h = (pad_top + content_y + pad_bot).min(geo.stage_h - 80.0);
        let card_x = (geo.stage_w - card_w) / 2.0;
        let card_y = (geo.stage_h - card_h) / 2.0;
        let ct = (now.saturating_duration_since(self.cable_start).as_secs_f32() / 0.32).clamp(0.0, 1.0);
        let ce = paint::ease_out(ct);
        let cy = card_y + 16.0 * (1.0 - ce);
        let radius_px = 56.0 * s;
        let card_rect = rect_ltrb(card_x * s, cy * s, (card_x + card_w) * s, (cy + card_h) * s);

        // The modal clips everything to the stage, like `overflow: hidden`.
        hits.push(Hit {
            rect: px_stage.hit(),
            action: HitAction::Block,
            cursor: CursorKind::Arrow,
        });
        let stage_origin = px_stage.origin();
        let card_origin = (stage_origin.0 + card_x * s, stage_origin.1 + cy * s);
        hits.push(Hit {
            rect: [card_origin.0, card_origin.1, card_w * s, card_h * s],
            action: HitAction::Block,
            cursor: CursorKind::Arrow,
        });

        paint::shadow_rr(&mut modal, card_rect, radius_px, 86.0 * s, 34.0 * s, Color::from_rgba8(0, 0, 0, 122));
        let cw = (card_w * s).round().max(1.0) as u32;
        let ch = (card_h * s).round().max(1.0) as u32;
        if let Some(mut card) = Pixmap::new(cw, ch) {
            let cfull = rect_ltrb(0.0, 0.0, cw as f32, ch as f32);
            paint::fill_rr_vgrad(
                &mut card,
                cfull,
                radius_px,
                &[
                    (0.0, [246, 246, 250, 255]),
                    (0.04, [232, 232, 238, 255]),
                    (1.0, [223, 223, 231, 255]),
                ],
            );
            self.replay_ops(
                &mut card,
                &ops,
                s,
                (pad_x, pad_top),
                stage_origin,
                (card_x + pad_x, cy + pad_top),
                (cy, cy + card_h),
                state,
                now,
                hits,
            );
            if let Some(mask) = paint::rr_mask(cw, ch, 0.0, 0.0, cw as f32, ch as f32, radius_px) {
                card.apply_mask(&mask);
            }
            let pp = PixmapPaint { opacity: ce, ..Default::default() };
            let px_x = (card_x * s).round() as i32;
            let px_y = (cy * s).round() as i32;
            modal.draw_pixmap(px_x, px_y, card.as_ref(), &pp, Transform::identity(), None);
        }
        paint::inner_top_highlight(&mut modal, card_rect, radius_px, 1.5 * s, Color::from_rgba8(255, 255, 255, (217.0 * ce).round() as u8));
        paint::stroke_rr(&mut modal, card_rect, radius_px, Color::from_rgba8(255, 255, 255, (115.0 * ce).round() as u8), 1.5 * s);
        let lctx = paint::Ctx { s, tx: 0.0, ty: 0.0 };
        self.draw_alerts(&mut modal, lctx, geo, state, now);

        if let Some(mask) = paint::rr_mask(sw, sh, 0.0, 0.0, sw as f32, sh as f32, geo.stage_radius(&px_stage)) {
            modal.apply_mask(&mask);
        }
        let pp = PixmapPaint::default();
        pix.draw_pixmap(px_stage.x, px_stage.y, modal.as_ref(), &pp, Transform::identity(), None);
    }

    /// Yes/no confirmation modal for destructive re-pair actions. Rendered on
    /// top of every other stage layer (settings sheet or cable prompt) and
    /// clipped to the rounded device screen.
    pub(super) fn draw_confirm(
        &mut self,
        pix: &mut Pixmap,
        state: &UiState,
        geo: &Geo,
        now: Instant,
        hits: &mut Vec<Hit>,
    ) {
        let Some(kind) = state.confirm_kind else {
            return;
        };
        let s = geo.ctx.s;
        let px = geo.stage_px();
        let (sw, sh) = (px.w, px.h);
        let Some(mut modal) = Pixmap::new(sw, sh) else {
            return;
        };
        let t = (now.saturating_duration_since(self.confirm_start).as_secs_f32() / 0.18).clamp(0.0, 1.0);
        let fade = paint::ease_out(t);
        let full = rect_ltrb(0.0, 0.0, sw as f32, sh as f32);
        let scrim = paint::solid_paint(Color::from_rgba8(8, 9, 14, (148.0 * fade).round() as u8));
        modal.fill_rect(full, &scrim, Transform::identity(), None);

        let card_w = 620.0f32.min(geo.stage_w - 80.0);
        let content_w = card_w - 108.0;
        let (title, lead) = match kind {
            ConfirmKind::SettingsRepair => (
                "Re-pair iPhone?",
                "Semua data pairing dan pengaturan di PC ini akan dihapus, lalu wizard dimulai ulang dari langkah USB.",
            ),
            ConfirmKind::CableRepair => (
                "Re-pair lewat kabel?",
                "Semua data pairing dan pengaturan di PC ini akan dihapus, lalu wizard dimulai ulang dari langkah USB.",
            ),
        };
        let (ops, content_y) = {
            let mut b = Builder::new(self, s, content_w);
            b.hero("cable", [255, 149, 0], "KONFIRMASI", title, lead);
            b.gap(22.0);
            b.pill("Ya, Re-pair", HitAction::ConfirmYes, true, false, 84.0, 28.0);
            b.gap(22.0);
            b.pill("Batal", HitAction::ConfirmNo, true, true, 84.0, 28.0);
            b.finish()
        };
        let pad_x = 54.0;
        let pad_top = 48.0;
        let pad_bot = 54.0;
        let card_h = (pad_top + content_y + pad_bot).min(geo.stage_h - 80.0);
        let card_x = (geo.stage_w - card_w) / 2.0;
        let card_y = (geo.stage_h - card_h) / 2.0;
        let ct = (now.saturating_duration_since(self.confirm_start).as_secs_f32() / 0.20).clamp(0.0, 1.0);
        let ce = paint::ease_out(ct);
        let cy = card_y + 16.0 * (1.0 - ce);
        let radius_px = 56.0 * s;
        let card_rect = rect_ltrb(card_x * s, cy * s, (card_x + card_w) * s, (cy + card_h) * s);

        hits.push(Hit {
            rect: px.hit(),
            action: HitAction::Block,
            cursor: CursorKind::Arrow,
        });
        let stage_origin = px.origin();
        let card_origin = (stage_origin.0 + card_x * s, stage_origin.1 + cy * s);
        hits.push(Hit {
            rect: [card_origin.0, card_origin.1, card_w * s, card_h * s],
            action: HitAction::Block,
            cursor: CursorKind::Arrow,
        });

        paint::shadow_rr(&mut modal, card_rect, radius_px, 86.0 * s, 34.0 * s, Color::from_rgba8(0, 0, 0, 122));
        let cw = (card_w * s).round().max(1.0) as u32;
        let ch = (card_h * s).round().max(1.0) as u32;
        if let Some(mut card) = Pixmap::new(cw, ch) {
            let cfull = rect_ltrb(0.0, 0.0, cw as f32, ch as f32);
            paint::fill_rr_vgrad(
                &mut card,
                cfull,
                radius_px,
                &[
                    (0.0, [246, 246, 250, 255]),
                    (0.04, [232, 232, 238, 255]),
                    (1.0, [223, 223, 231, 255]),
                ],
            );
            self.replay_ops(
                &mut card,
                &ops,
                s,
                (pad_x, pad_top),
                stage_origin,
                (card_x + pad_x, cy + pad_top),
                (cy, cy + card_h),
                state,
                now,
                hits,
            );
            if let Some(mask) = paint::rr_mask(cw, ch, 0.0, 0.0, cw as f32, ch as f32, radius_px) {
                card.apply_mask(&mask);
            }
            let pp = PixmapPaint { opacity: ce, ..Default::default() };
            modal.draw_pixmap(
                (card_x * s).round() as i32,
                (cy * s).round() as i32,
                card.as_ref(),
                &pp,
                Transform::identity(),
                None,
            );
        }
        paint::inner_top_highlight(&mut modal, card_rect, radius_px, 1.5 * s, Color::from_rgba8(255, 255, 255, (217.0 * ce).round() as u8));
        paint::stroke_rr(&mut modal, card_rect, radius_px, Color::from_rgba8(255, 255, 255, (115.0 * ce).round() as u8), 1.5 * s);

        if let Some(mask) = paint::rr_mask(sw, sh, 0.0, 0.0, sw as f32, sh as f32, geo.stage_radius(&px)) {
            modal.apply_mask(&mask);
        }
        let pp = PixmapPaint::default();
        pix.draw_pixmap(px.x, px.y, modal.as_ref(), &pp, Transform::identity(), None);
    }

    /// Replays laid-out card ops into `target`. `draw_base` is the content
    /// origin in design px inside `target`; `hit_base` is the content origin
    /// relative to `hit_origin` in window px; `clip` bounds the visible y range
    /// in the same space as `hit_base`.
    #[allow(clippy::too_many_arguments)]
    fn replay_ops(
        &mut self,
        target: &mut Pixmap,
        ops: &[Op],
        s: f32,
        draw_base: (f32, f32),
        hit_origin: (f32, f32),
        hit_base: (f32, f32),
        clip: (f32, f32),
        state: &UiState,
        now: Instant,
        hits: &mut Vec<Hit>,
    ) {
        let dx = draw_base.0;
        let dy = draw_base.1;
        for op in ops {
            match op {
                Op::Segs { y, active } => {
                    let seg_gap = 13.0;
                    let area_w = target.width() as f32 / s - 2.0 * dx;
                    let seg_w = (area_w - 2.0 * seg_gap) / 3.0;
                    let py = dy + *y;
                    for i in 0..3 {
                        let px = dx + i as f32 * (seg_w + seg_gap);
                        let r = rect_ltrb(px * s, py * s, (px + seg_w) * s, (py + 10.0) * s);
                        let c = if i < *active { BLUE } else { [188, 188, 194, 255] };
                        paint::fill_rr(target, r, 5.0 * s, paint::color(c));
                    }
                }
                Op::Hero { y, hero } => {
                    let rx = dx;
                    let ry = dy + *y;
                    let s2 = s;
                    let tr = rect_ltrb(
                        rx * s2,
                        ry * s2,
                        (rx + HERO_TILE) * s2,
                        (ry + HERO_TILE) * s2,
                    );
                    let tile_r = HERO_TILE_RADIUS * s2;
                    let [tr_r, tr_g, tr_b] = hero.tint;
                    let light = shade(hero.tint, 0.30);
                    let deep = shade(hero.tint, -0.16);
                    let glow = rect_ltrb(
                        tr.left(),
                        tr.top() + 12.0 * s2,
                        tr.right(),
                        tr.bottom() + 12.0 * s2,
                    );
                    paint::glow_rr(
                        target,
                        glow,
                        tile_r,
                        28.0 * s2,
                        Color::from_rgba8(tr_r, tr_g, tr_b, 160),
                    );
                    paint::shadow_rr(
                        target,
                        tr,
                        tile_r,
                        18.0 * s2,
                        6.0 * s2,
                        Color::from_rgba8(tr_r / 3, tr_g / 3, tr_b / 3, 76),
                    );
                    paint::fill_rr_linear(
                        target,
                        tr,
                        tile_r,
                        (tr.left(), tr.top()),
                        (tr.right(), tr.bottom()),
                        &[
                            (0.0, [light[0], light[1], light[2], 255]),
                            (0.52, [tr_r, tr_g, tr_b, 255]),
                            (1.0, [deep[0], deep[1], deep[2], 255]),
                        ],
                    );
                    paint::inner_top_highlight(
                        target,
                        tr,
                        tile_r,
                        1.5 * s2,
                        Color::from_rgba8(255, 255, 255, 104),
                    );
                    paint::stroke_rr(
                        target,
                        tr,
                        tile_r,
                        Color::from_rgba8(255, 255, 255, 76),
                        1.2 * s2,
                    );
                    let glyph = 44.0;
                    icons::draw(
                        target,
                        hero.icon,
                        (rx + (HERO_TILE - glyph) / 2.0) * s2,
                        (ry + (HERO_TILE - glyph) / 2.0) * s2,
                        glyph * s2,
                        1.9,
                        Color::from_rgba8(255, 255, 255, 255),
                    );
                    let accent = shade(hero.tint, -0.22);
                    let eyebrow_spec = TextSpec::single(
                        hero.eyebrow.clone(),
                        21.0 * s2,
                        700,
                        [accent[0], accent[1], accent[2], 255],
                        28.0 * s2,
                    );
                    self.text.draw(
                        target,
                        &eyebrow_spec,
                        rx * s2,
                        (ry + HERO_EYEBROW_TOP) * s2,
                    );
                    self.text.draw(target, &hero.title, rx * s2, (ry + hero.title_y) * s2);
                    self.text.draw(target, &hero.lead, rx * s2, (ry + hero.lead_y) * s2);
                }
                Op::Text { spec, x, y } => {
                    self.text.draw(target, spec, (dx + *x) * s, (dy + *y) * s);
                }
                Op::Marker { text, y } => {
                    let spec = TextSpec::single(text.clone(), 24.0 * s, 650, [76, 76, 88, 255], 36.0 * s);
                    let (w, _) = self.text.measure(&spec);
                    self.text.draw(target, &spec, dx * s + (34.0 - 6.0) * s - w, (dy + *y) * s);
                }
                Op::Row { y, row } => {
                    let hy = hit_base.1 + *y;
                    let hx = hit_base.0;
                    let rx = dx;
                    let ry = dy + *y;
                    let area_w = target.width() as f32 / s - 2.0 * dx;
                    let rr = rect_ltrb(rx * s, ry * s, (rx + area_w) * s, (ry + 86.0) * s);
                    let hover_rect = rect_ltrb(
                        hit_origin.0 + hx * s,
                        hit_origin.1 + hy * s,
                        hit_origin.0 + (hx + area_w) * s,
                        hit_origin.1 + (hy + 86.0) * s,
                    );
                    let hot = row.action.is_some() && self.hovered(hover_rect);
                    paint::shadow_rr(target, rr, ROW_RADIUS * s, 12.0 * s, 3.0 * s, Color::from_rgba8(0, 0, 0, 20));
                    paint::fill_rr(target, rr, ROW_RADIUS * s, if hot { paint::rgb(244, 246, 250) } else { paint::rgb(255, 255, 255) });
                    paint::stroke_rr(target, rr, ROW_RADIUS * s, Color::from_rgba8(0, 0, 0, 14), 1.0 * s);

                    let inner_w = rr.width() - 64.0 * s;
                    let label_spec = match &row.trailing {
                        Trailing::Action(label) => {
                            let spec = TextSpec::single(label.clone(), 28.0 * s, 600, BLUE, 36.0 * s);
                            let (aw, ah) = self.text.measure(&spec);
                            self.text.draw(target, &spec, rr.right() - 32.0 * s - aw, ry * s + (86.0 * s - ah) / 2.0);
                            let label_max = (inner_w - aw - 20.0 * s).max(0.0);
                            let label = self.text.fit_single_line(&row.label, 28.0 * s, 500, INK, 36.0 * s, label_max);
                            TextSpec::single(label, 28.0 * s, 500, INK, 36.0 * s)
                        }
                        Trailing::Input { field, text, placeholder, masked } => {
                            let focused = state.focus == *field;
                            if focused {
                                let ring = rect_ltrb(rr.left() - 1.5 * s, rr.top() - 1.5 * s, rr.right() + 1.5 * s, rr.bottom() + 1.5 * s);
                                paint::stroke_rr(target, ring, (ROW_RADIUS + 1.5) * s, paint::color(BLUE), 3.0 * s);
                            }
                            // Give the label its natural width first, then fit
                            // the value or placeholder into the remaining row.
                            let (label, shown, color) = fit_input_row(
                                &mut self.text,
                                &row.label,
                                text,
                                placeholder,
                                *masked,
                                rr.width(),
                                s,
                            );
                            let label_spec = TextSpec::single(label, 28.0 * s, 500, INK, 36.0 * s);
                            let spec = TextSpec::single(shown, 28.0 * s, 500, color, 36.0 * s);
                            let (iw, ih) = self.text.measure(&spec);
                            let ix = rr.right() - 32.0 * s - iw;
                            let iy = ry * s + (86.0 * s - ih) / 2.0;
                            if focused && state.field_selected && !text.is_empty() {
                                let sel = rect_ltrb(
                                    ix - 2.0 * s,
                                    iy - 1.0 * s,
                                    ix + iw + 2.0 * s,
                                    iy + ih + 1.0 * s,
                                );
                                paint::fill_rr(
                                    target,
                                    sel,
                                    5.0 * s,
                                    Color::from_rgba8(0, 122, 255, 64),
                                );
                            }
                            self.text.draw(target, &spec, ix, iy);
                            if focused && !state.field_selected {
                                let elapsed = now.saturating_duration_since(state.field_blink).as_secs_f32();
                                if elapsed % 1.06 < 0.53 {
                                    let caret = rect_ltrb(
                                        rr.right() - 31.0 * s,
                                        ry * s + 26.0 * s,
                                        rr.right() - 28.0 * s,
                                        ry * s + 60.0 * s,
                                    );
                                    paint::fill_rr(target, caret, 1.5 * s, paint::color(BLUE));
                                }
                            }
                            label_spec
                        }
                    };
                    let (_, lh) = self.text.measure(&label_spec);
                    self.text.draw(target, &label_spec, rr.left() + 32.0 * s, ry * s + (86.0 * s - lh) / 2.0);

                    let visible = hy >= clip.0 - 0.5 && hy + 86.0 <= clip.1 + 0.5;
                    if visible {
                        if let Some(action) = &row.action {
                            hits.push(local_hit(hit_origin, s, hx, hy, area_w, 86.0, action.clone(), CursorKind::Hand));
                        } else if let Trailing::Input { field, .. } = &row.trailing {
                            hits.push(local_hit(hit_origin, s, hx, hy, area_w, 86.0, HitAction::Focus(*field), CursorKind::IBeam));
                        }
                    }
                }
                Op::Status { y, h, stage, msg, cancel } => {
                    let area_w = target.width() as f32 / s - 2.0 * dx;
                    let rx = dx;
                    let ry = dy + *y;
                    let rr = rect_ltrb(rx * s, ry * s, (rx + area_w) * s, (ry + *h) * s);
                    paint::shadow_rr(target, rr, 28.0 * s, 3.0 * s, 1.0 * s, Color::from_rgba8(0, 0, 0, 13));
                    paint::fill_rr(target, rr, 28.0 * s, Color::from_rgba8(255, 255, 255, 199));
                    paint::inner_top_highlight(target, rr, 28.0 * s, 1.0 * s, Color::from_rgba8(255, 255, 255, 217));
                    paint::stroke_rr(target, rr, 28.0 * s, Color::from_rgba8(255, 255, 255, 230), 1.5 * s);

                    let cancel_room = cancel.as_ref().map(|(_, _, w)| w + 18.0).unwrap_or(0.0);
                    let text_w = area_w - 24.0 - 32.0 - 18.0 - 24.0 - cancel_room;
                    let spin_cx = (rx + 24.0 + 16.0) * s;
                    let spin_cy = (ry + 22.0 + 16.0) * s;
                    let ring_r = 14.0 * s;
                    if let Some(circle) = paint::circle_path(spin_cx, spin_cy, ring_r) {
                        paint::stroke_path(target, &circle, Color::from_rgba8(0, 0, 0, 31), 4.0 * s, LineCap::Butt);
                    }
                    let angle = (now.saturating_duration_since(self.started).as_secs_f32() / 0.9).fract() * std::f32::consts::TAU;
                    paint::ring_arc(target, spin_cx, spin_cy, ring_r, angle, 1.9, paint::color(BLUE), 4.0 * s);

                    let stage_spec = TextSpec::single(stage.clone(), 26.0 * s, 650, INK, 32.5 * s).wrap(text_w * s);
                    let (_, sh) = self.text.draw(target, &stage_spec, (rx + 74.0) * s, (ry + 22.5) * s);
                    if !msg.is_empty() {
                        let msg_spec = TextSpec::single(msg.clone(), 22.0 * s, 450, MSG_INK, 29.7 * s).wrap(text_w * s);
                        self.text.draw(target, &msg_spec, (rx + 74.0) * s, (ry + 22.5) * s + sh + 4.0 * s);
                    }
                    if let Some((label, action, w)) = cancel {
                        let spec = TextSpec::single(label.clone(), 24.0 * s, 500, BLUE, 32.0 * s);
                        let (_, lh) = self.text.measure(&spec);
                        let cx = rx + area_w - 24.0 - *w;
                        self.text.draw(target, &spec, cx * s + 6.0 * s, ry * s + (*h * s - lh) / 2.0);
                        let hy = hit_base.1 + *y;
                        if hy >= clip.0 - 0.5 && hy + *h <= clip.1 + 0.5 {
                            hits.push(local_hit(
                                hit_origin,
                                s,
                                hit_base.0 + area_w - 24.0 - *w,
                                hy + 8.0,
                                *w,
                                *h - 16.0,
                                action.clone(),
                                CursorKind::Hand,
                            ));
                        }
                    }
                }
                Op::Banner { y, h, text, ok } => {
                    let area_w = target.width() as f32 / s - 2.0 * dx;
                    let rx = dx;
                    let ry = dy + *y;
                    let rr = rect_ltrb(rx * s, ry * s, (rx + area_w) * s, (ry + *h) * s);
                    let (bg, border, fg) = if *ok {
                        ([52, 199, 89, 41], [52, 199, 89, 97], OK_TEXT)
                    } else {
                        ([255, 59, 48, 31], [255, 59, 48, 77], ERR_TEXT)
                    };
                    paint::fill_rr(target, rr, 24.0 * s, paint::color(bg));
                    paint::stroke_rr(target, rr, 24.0 * s, paint::color(border), 1.5 * s);
                    let spec = TextSpec::single(text.clone(), 22.0 * s, 450, fg, 31.9 * s).wrap((area_w - 47.0) * s);
                    self.text.draw(target, &spec, (rx + 23.5) * s, (ry + 19.5) * s);
                }
                Op::Pill { y, pill } => {
                    let area_w = target.width() as f32 / s - 2.0 * dx;
                    let hx = hit_base.0;
                    let hy = hit_base.1 + *y;
                    let rx = dx;
                    let ry = dy + *y;
                    let rr = rect_ltrb(rx * s, ry * s, (rx + area_w) * s, (ry + pill.height) * s);
                    let radius = pill.height / 2.0 * s;
                    let hover_rect = rect_ltrb(
                        hit_origin.0 + hx * s,
                        hit_origin.1 + hy * s,
                        hit_origin.0 + (hx + area_w) * s,
                        hit_origin.1 + (hy + pill.height) * s,
                    );
                    let hot = pill.enabled && self.hovered(hover_rect);
                    let k = if pill.enabled { 1.0 } else { 0.55 };
                    let (label_color, weight) = if pill.secondary {
                        paint::shadow_rr(target, rr, radius, 8.0 * s, 2.0 * s, Color::from_rgba8(0, 0, 0, 24));
                        let fill = if hot { [236, 244, 255, 255] } else { [255, 255, 255, 255] };
                        paint::fill_rr(target, rr, radius, Color::from_rgba8(fill[0], fill[1], fill[2], fill[3]));
                        paint::stroke_rr(target, rr, radius, Color::from_rgba8(0, 0, 0, 16), 1.0 * s);
                        (with_alpha(BLUE, k), 600)
                    } else if pill.enabled {
                        let top = if hot { [28, 144, 255, 255] } else { [12, 132, 255, 255] };
                        let bottom = if hot { [0, 114, 244, 255] } else { [0, 100, 230, 255] };
                        paint::glow_rr(target, rr, radius, 14.0 * s, Color::from_rgba8(0, 110, 245, 90));
                        paint::shadow_rr(target, rr, radius, 12.0 * s, 5.0 * s, Color::from_rgba8(0, 62, 170, 84));
                        paint::fill_rr_vgrad(target, rr, radius, &[(0.0, top), (1.0, bottom)]);
                        paint::inner_top_highlight(target, rr, radius, 1.4 * s, Color::from_rgba8(255, 255, 255, 72));
                        paint::stroke_rr(target, rr, radius, Color::from_rgba8(255, 255, 255, 34), 1.0 * s);
                        ([255, 255, 255, 255], 600)
                    } else {
                        paint::fill_rr(target, rr, radius, Color::from_rgba8(120, 120, 128, 56));
                        ([60, 60, 67, 122], 600)
                    };
                    let spec = TextSpec::single(pill.label.clone(), pill.font * s, weight, label_color, pill.font * 1.2 * s);
                    let (tw, th) = self.text.measure(&spec);
                    self.text.draw(target, &spec, rr.left() + (rr.width() - tw) / 2.0, rr.top() + (rr.height() - th) / 2.0);
                    let visible = hy >= clip.0 - 0.5 && hy + pill.height <= clip.1 + 0.5;
                    if visible {
                        let (action, cursor) = if pill.enabled {
                            (pill.action.clone(), CursorKind::Hand)
                        } else {
                            (HitAction::Block, CursorKind::Arrow)
                        };
                        hits.push(local_hit(hit_origin, s, hx, hy, area_w, pill.height, action, cursor));
                    }
                }
                Op::Link { y, link } => {
                    let area_w = target.width() as f32 / s - 2.0 * dx;
                    let hx = hit_base.0 + (area_w - link.width) / 2.0;
                    let hy = hit_base.1 + *y;
                    let rx = dx + (area_w - link.width) / 2.0;
                    let ry = dy + *y;
                    let hover_rect = rect_ltrb(
                        hit_origin.0 + hx * s,
                        hit_origin.1 + hy * s,
                        hit_origin.0 + (hx + link.width) * s,
                        hit_origin.1 + (hy + 40.0) * s,
                    );
                    let hot = self.hovered(hover_rect);
                    if hot {
                        let pill_bg = rect_ltrb(
                            (rx - 10.0) * s,
                            (ry + 1.0) * s,
                            (rx + link.width + 10.0) * s,
                            (ry + 39.0) * s,
                        );
                        paint::fill_rr(target, pill_bg, 19.0 * s, Color::from_rgba8(0, 122, 255, 22));
                    }
                    let color = if hot { [0, 104, 224, 255] } else { BLUE };
                    let spec = TextSpec::single(link.label.clone(), 28.0 * s, 600, color, 40.0 * s);
                    self.text.draw(target, &spec, (rx + 14.0) * s, ry * s);
                    if hy >= clip.0 - 0.5 && hy + 40.0 <= clip.1 + 0.5 {
                        hits.push(local_hit(hit_origin, s, hx, hy, link.width, 40.0, link.action.clone(), CursorKind::Hand));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_headers_cover_all_onboarding_steps() {
        let headers: Vec<StepHeader> = (1..=4).map(step_header).collect();
        assert_eq!(
            headers.iter().map(|h| h.segments).collect::<Vec<_>>(),
            vec![1, 1, 2, 3]
        );
        for (i, h) in headers.iter().enumerate() {
            assert!(!h.eyebrow.is_empty(), "step {} eyebrow", i + 1);
            assert!(!h.title.is_empty(), "step {} title", i + 1);
            assert!(!h.lead.is_empty(), "step {} lead", i + 1);
            assert!(!icons::icon(h.icon).is_empty(), "step {} icon", i + 1);
        }
        // Every step gets its own glyph and accent so the panes read apart.
        for i in 0..headers.len() {
            for j in i + 1..headers.len() {
                assert_ne!(headers[i].icon, headers[j].icon);
                assert_ne!(headers[i].tint, headers[j].tint);
            }
        }
        // Unknown steps fall back to the final pane instead of panicking.
        assert_eq!(step_header(9), step_header(4));
    }

    #[test]
    fn tailscale_step_always_exposes_hint_and_manual_ip_even_when_logged_out() {
        use crate::ui::state::TailscaleDevice;
        let s = 1108.0 / 1920.0;
        let content_w = CARD_W - 2.0 * CARD_PAD_X;
        let mut renderer = Renderer::new();
        let blocked_hint = "Tailscale di PC ini belum login (NeedsLogin). Boleh dilewati atau isi IP manual.";
        let mut state = UiState {
            wizard_step: 3,
            ts_hint: blocked_hint.into(),
            ts_error: Some("Tailscale di PC ini belum login (NeedsLogin).".into()),
            ..Default::default()
        };

        let manual_ip = |ops: &[Op]| {
            ops.iter().any(|op| {
                matches!(
                    op,
                    Op::Row { row, .. } if row.label == "IP manual"
                        && matches!(
                            &row.trailing,
                            Trailing::Input { field: FocusField::TsIp, .. }
                        )
                )
            })
        };

        let (ops, _) = renderer.layout_wizard(&state, s, content_w);
        assert!(manual_ip(&ops), "manual IP row must exist while logged out");
        assert!(ops.iter().any(|op| matches!(
            op,
            Op::Text { spec, .. }
                if spec.spans.iter().any(|span| span.text == blocked_hint)
        )));
        assert!(ops.iter().any(|op| matches!(
            op,
            Op::Banner { text, ok: false, .. } if text.contains("NeedsLogin")
        )));

        state.ts_error = None;
        state.ts_hint = "Tailscale aktif. Pilih perangkat atau isi IP manual.".into();
        state.ts_devices.push(TailscaleDevice {
            hostname: "iphone".into(),
            dns_name: "iphone.tail.ts.net".into(),
            ip: "100.64.0.2".into(),
        });
        let (ops, _) = renderer.layout_wizard(&state, s, content_w);
        assert!(manual_ip(&ops), "manual IP row must stay visible beside peers");
        assert!(ops.iter().any(|op| matches!(
            op,
            Op::Row { row, .. }
                if row.action == Some(HitAction::TsDevice(0))
        )));
    }

    #[test]
    fn hero_layout_stacks_tile_eyebrow_title_and_lead() {
        const {
            assert!(HERO_EYEBROW_TOP > HERO_TILE);
            assert!(HERO_TITLE_TOP > HERO_EYEBROW_TOP + HERO_EYEBROW_LINE);
            assert!(HERO_LEAD_GAP > 0.0);
            assert!(HERO_BOTTOM > 0.0);
        }
    }

    #[test]
    fn shade_blends_tint_both_directions() {
        assert_eq!(shade([100, 100, 100], 0.0), [100, 100, 100]);
        assert_eq!(shade([100, 100, 100], -1.0), [0, 0, 0]);
        assert_eq!(shade([100, 100, 100], 1.0), [255, 255, 255]);
        let lighter = shade([0, 100, 200], 0.5);
        assert_eq!(lighter, [128, 178, 228]);
        let darker = shade([0, 100, 200], -0.25);
        assert_eq!(darker, [0, 75, 150]);
    }

    #[test]
    fn masked_input_caps_bullets_for_long_secrets() {
        assert_eq!(masked_input(""), "");
        assert_eq!(masked_input("1234"), "••••");
        assert_eq!(masked_input(&"x".repeat(4096)).chars().count(), 18);
    }

    #[test]
    fn credential_row_keeps_label_and_placeholder_readable() {
        let mut text = TextEngine::new();
        // Scale of a 739x1108 window (the acceptance window that exposed the bug).
        let s = 1108.0 / 1920.0;
        let row_w = (CARD_W - 2.0 * CARD_PAD_X) * s;
        let (label, shown, _) = fit_input_row(
            &mut text,
            "PIN / Password",
            "",
            "4–8 digit / password",
            true,
            row_w,
            s,
        );
        assert_eq!(label, "PIN / Password");
        assert_eq!(shown, "4–8 digit / password");
        let (label_w, _) =
            text.measure(&TextSpec::single(label, 28.0 * s, 500, INK, 36.0 * s));
        let (shown_w, _) =
            text.measure(&TextSpec::single(shown, 28.0 * s, 500, INK, 36.0 * s));
        let inner_w = row_w - 64.0 * s;
        assert!(
            label_w + shown_w + 20.0 * s <= inner_w + 0.5,
            "label and placeholder must not overlap"
        );
    }
}
