//! Minimal SVG path parser and the 24x24 icon table used by the rail and cards.
//! Supports M/L/H/V/C/S/Q/T/A/Z (absolute and relative).

use tiny_skia::{Color, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke, Transform};

#[derive(Clone, Copy)]
pub enum Prim {
    Path(&'static str),
    Rect(f32, f32, f32, f32, f32),
    Circle(f32, f32, f32),
    Dot(f32, f32, f32),
}

static HOUSE: &[Prim] = &[
    Prim::Path("M4 11.5 12 5l8 6.5"),
    Prim::Path("M6.5 10.5V19h11v-8.5"),
    Prim::Path("M10 19v-4.5h4V19"),
];
static LOCK: &[Prim] = &[
    Prim::Rect(5.5, 10.5, 13.0, 9.0, 2.6),
    Prim::Path("M8.5 10.5V8a3.5 3.5 0 0 1 7 0v2.5"),
];
static SPEAKER_PLUS: &[Prim] = &[
    Prim::Path("M4 10v4h3.2L12 18V6l-4.8 4z"),
    Prim::Path("M15.5 9.5a3.5 3.5 0 0 1 0 5"),
    Prim::Path("M18 7.5a6.5 6.5 0 0 1 0 9"),
];
static SPEAKER_MINUS: &[Prim] = &[
    Prim::Path("M4 10v4h3.2L12 18V6l-4.8 4z"),
    Prim::Path("M15.5 12h4.5"),
];
static SPEAKER_SLASH: &[Prim] = &[
    Prim::Path("M4 10v4h3.2L12 18V6l-4.8 4z"),
    Prim::Path("M16 10l4 4M20 10l-4 4"),
];
static SUN_MAX: &[Prim] = &[
    Prim::Circle(12.0, 12.0, 3.6),
    Prim::Path("M12 3.5v2M12 18.5v2M3.5 12h2M18.5 12h2M6 6l1.4 1.4M16.6 16.6 18 18M18 6l-1.4 1.4M7.4 16.6 6 18"),
];
static SUN_MIN: &[Prim] = &[
    Prim::Circle(12.0, 12.0, 3.2),
    Prim::Path("M12 5v1.2M12 17.8V19M5 12h1.2M17.8 12H19"),
];
static WAVEFORM: &[Prim] = &[Prim::Path("M4 12h2M8 8v8M12 5v14M16 8v8M20 12h-2")];
static PROGRAMMABLE: &[Prim] = &[Prim::Circle(12.0, 12.0, 7.2), Prim::Dot(12.0, 12.0, 2.4)];
static CAMERA: &[Prim] = &[
    Prim::Rect(4.0, 7.5, 16.0, 11.0, 3.0),
    Prim::Path("M8.5 7.5 10 5.5h4l1.5 2"),
    Prim::Circle(12.0, 13.0, 3.0),
];
static UNLOCK: &[Prim] = &[
    Prim::Rect(5.0, 11.0, 14.0, 9.5, 2.8),
    Prim::Path("M8.5 11V8a3.5 3.5 0 0 1 6.8-1.2"),
    Prim::Dot(12.0, 15.7, 1.1),
];
static CLIP: &[Prim] = &[
    Prim::Rect(6.0, 4.5, 12.0, 15.0, 2.6),
    Prim::Path("M9.5 4.5V3.6h5v.9"),
    Prim::Path("M9 10h6M9 13.4h6M9 16.8h3.5"),
];
static SETTINGS: &[Prim] = &[
    Prim::Circle(12.0, 12.0, 3.0),
    Prim::Path("M12 3.2v2.1M12 18.7v2.1M3.2 12h2.1M18.7 12h2.1M5.8 5.8l1.5 1.5M16.7 16.7l1.5 1.5M18.2 5.8l-1.5 1.5M7.3 16.7l-1.5 1.5"),
];
static MINIMIZE: &[Prim] = &[Prim::Path("M5 12h14")];
static CLOSE: &[Prim] = &[Prim::Path("M6 6l12 12M18 6L6 18")];
static DRAG: &[Prim] = &[
    Prim::Dot(9.0, 7.0, 1.4),
    Prim::Dot(15.0, 7.0, 1.4),
    Prim::Dot(9.0, 12.0, 1.4),
    Prim::Dot(15.0, 12.0, 1.4),
    Prim::Dot(9.0, 17.0, 1.4),
    Prim::Dot(15.0, 17.0, 1.4),
];
static CABLE: &[Prim] = &[
    Prim::Path("M9 3v5M15 3v5"),
    Prim::Path("M7 8h10v3.5a5 5 0 0 1-10 0z"),
    Prim::Path("M12 16.5V21"),
];
static GLOBE: &[Prim] = &[
    Prim::Circle(12.0, 12.0, 8.5),
    Prim::Path("M3.5 12h17"),
    Prim::Path("M12 3.5c2.6 2.6 4 5.5 4 8.5s-1.4 5.9-4 8.5c-2.6-2.6-4-5.5-4-8.5s1.4-5.9 4-8.5z"),
];

pub fn icon(name: &str) -> &'static [Prim] {
    match name {
        "house" => HOUSE,
        "lock" => LOCK,
        "speaker.plus" => SPEAKER_PLUS,
        "speaker.minus" => SPEAKER_MINUS,
        "speaker.slash" => SPEAKER_SLASH,
        "sun.max" => SUN_MAX,
        "sun.min" => SUN_MIN,
        "waveform" => WAVEFORM,
        "button.programmable" => PROGRAMMABLE,
        "camera" => CAMERA,
        "unlock" => UNLOCK,
        "clip" => CLIP,
        "settings" => SETTINGS,
        "minimize" => MINIMIZE,
        "close" => CLOSE,
        "drag" => DRAG,
        "cable" => CABLE,
        "globe" => GLOBE,
        _ => PROGRAMMABLE,
    }
}

/// Paints an icon inside a `size` x `size` box whose top-left is `(left, top)`
/// in pixmap pixels. `stroke_vb` is the stroke width in the 24-unit viewBox.
pub fn draw(
    pixmap: &mut Pixmap,
    name: &str,
    left: f32,
    top: f32,
    size: f32,
    stroke_vb: f32,
    color: Color,
) {
    let k = size / 24.0;
    let transform = Transform::from_scale(k, k).post_translate(left, top);
    let mut paint = Paint::default();
    paint.set_color(color);
    paint.anti_alias = true;
    let stroke = Stroke {
        width: stroke_vb,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Default::default()
    };
    for prim in icon(name) {
        match *prim {
            Prim::Path(d) => {
                let mut pb = PathBuilder::new();
                parse_path(d, &mut pb);
                if let Some(path) = pb.finish() {
                    pixmap.stroke_path(&path, &paint, &stroke, transform, None);
                }
            }
            Prim::Rect(x, y, w, h, r) => {
                let path = rounded_rect_vb(x, y, w, h, r);
                pixmap.stroke_path(&path, &paint, &stroke, transform, None);
            }
            Prim::Circle(cx, cy, r) => {
                if let Some(path) = PathBuilder::from_circle(cx, cy, r) {
                    pixmap.stroke_path(&path, &paint, &stroke, transform, None);
                }
            }
            Prim::Dot(cx, cy, r) => {
                if let Some(path) = PathBuilder::from_circle(cx, cy, r) {
                    pixmap.fill_path(&path, &paint, tiny_skia::FillRule::Winding, transform, None);
                }
            }
        }
    }
}

pub fn rounded_rect_vb(x: f32, y: f32, w: f32, h: f32, r: f32) -> tiny_skia::Path {
    let r = r.min(w / 2.0).min(h / 2.0);
    let mut pb = PathBuilder::new();
    let (l, t, rt, b) = (x, y, x + w, y + h);
    let k = r * 0.552_284_8;
    pb.move_to(l + r, t);
    pb.line_to(rt - r, t);
    pb.cubic_to(rt - r + k, t, rt, t + r - k, rt, t + r);
    pb.line_to(rt, b - r);
    pb.cubic_to(rt, b - r + k, rt - r + k, b, rt - r, b);
    pb.line_to(l + r, b);
    pb.cubic_to(l + r - k, b, l, b - r + k, l, b - r);
    pb.line_to(l, t + r);
    pb.cubic_to(l, t + r - k, l + r - k, t, l + r, t);
    pb.close();
    pb.finish().expect("rounded rect path")
}

struct Lex<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Lex<'a> {
    fn new(s: &'a str) -> Self {
        Self { b: s.as_bytes(), i: 0 }
    }
    fn skip(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b',' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }
    fn cmd(&mut self) -> Option<u8> {
        self.skip();
        if self.i < self.b.len() && self.b[self.i].is_ascii_alphabetic() {
            let c = self.b[self.i];
            self.i += 1;
            Some(c)
        } else {
            None
        }
    }
    fn has_num(&mut self) -> bool {
        self.skip();
        self.i < self.b.len()
            && (self.b[self.i].is_ascii_digit() || matches!(self.b[self.i], b'+' | b'-' | b'.'))
    }
    fn num(&mut self) -> f32 {
        self.skip();
        let start = self.i;
        if self.i < self.b.len() && matches!(self.b[self.i], b'+' | b'-') {
            self.i += 1;
        }
        while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
            self.i += 1;
        }
        if self.i < self.b.len() && self.b[self.i] == b'.' {
            self.i += 1;
            while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
                self.i += 1;
            }
        }
        if self.i < self.b.len() && matches!(self.b[self.i], b'e' | b'E') {
            let save = self.i;
            self.i += 1;
            if self.i < self.b.len() && matches!(self.b[self.i], b'+' | b'-') {
                self.i += 1;
            }
            if self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
                while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
                    self.i += 1;
                }
            } else {
                self.i = save;
            }
        }
        std::str::from_utf8(&self.b[start..self.i])
            .ok()
            .and_then(|s| s.parse::<f32>().ok())
            .unwrap_or(0.0)
    }
    /// Arc flags are single characters so compact paths like `a3.5 3.5 0 016.8-1.2` parse.
    fn flag(&mut self) -> bool {
        self.skip();
        if self.i < self.b.len() {
            match self.b[self.i] {
                b'0' => {
                    self.i += 1;
                    return false;
                }
                b'1' => {
                    self.i += 1;
                    return true;
                }
                _ => {}
            }
        }
        self.num() != 0.0
    }
}

pub fn parse_path(d: &str, pb: &mut PathBuilder) {
    let mut lex = Lex::new(d);
    let (mut cx, mut cy) = (0.0f32, 0.0f32);
    let (mut sx, mut sy) = (0.0f32, 0.0f32);
    let mut last_cubic: Option<(f32, f32)> = None;
    let mut last_quad: Option<(f32, f32)> = None;
    while let Some(cmd) = lex.cmd() {
        let rel = cmd.is_ascii_lowercase();
        match cmd.to_ascii_uppercase() {
            b'M' => {
                let mut first = true;
                while lex.has_num() {
                    let mut x = lex.num();
                    let mut y = lex.num();
                    if rel {
                        x += cx;
                        y += cy;
                    }
                    if first {
                        pb.move_to(x, y);
                        sx = x;
                        sy = y;
                        first = false;
                    } else {
                        pb.line_to(x, y);
                    }
                    cx = x;
                    cy = y;
                }
                last_cubic = None;
                last_quad = None;
            }
            b'L' => {
                while lex.has_num() {
                    let mut x = lex.num();
                    let mut y = lex.num();
                    if rel {
                        x += cx;
                        y += cy;
                    }
                    pb.line_to(x, y);
                    cx = x;
                    cy = y;
                }
                last_cubic = None;
                last_quad = None;
            }
            b'H' => {
                while lex.has_num() {
                    let mut x = lex.num();
                    if rel {
                        x += cx;
                    }
                    cx = x;
                    pb.line_to(cx, cy);
                }
                last_cubic = None;
                last_quad = None;
            }
            b'V' => {
                while lex.has_num() {
                    let mut y = lex.num();
                    if rel {
                        y += cy;
                    }
                    cy = y;
                    pb.line_to(cx, cy);
                }
                last_cubic = None;
                last_quad = None;
            }
            b'C' => {
                while lex.has_num() {
                    let (mut x1, mut y1, mut x2, mut y2, mut x, mut y) =
                        (lex.num(), lex.num(), lex.num(), lex.num(), lex.num(), lex.num());
                    if rel {
                        x1 += cx;
                        y1 += cy;
                        x2 += cx;
                        y2 += cy;
                        x += cx;
                        y += cy;
                    }
                    pb.cubic_to(x1, y1, x2, y2, x, y);
                    cx = x;
                    cy = y;
                    last_cubic = Some((x2, y2));
                    last_quad = None;
                }
            }
            b'S' => {
                while lex.has_num() {
                    let (mut x2, mut y2, mut x, mut y) = (lex.num(), lex.num(), lex.num(), lex.num());
                    if rel {
                        x2 += cx;
                        y2 += cy;
                        x += cx;
                        y += cy;
                    }
                    let (x1, y1) = match last_cubic {
                        Some((px, py)) => (2.0 * cx - px, 2.0 * cy - py),
                        None => (cx, cy),
                    };
                    pb.cubic_to(x1, y1, x2, y2, x, y);
                    cx = x;
                    cy = y;
                    last_cubic = Some((x2, y2));
                    last_quad = None;
                }
            }
            b'Q' => {
                while lex.has_num() {
                    let (mut x1, mut y1, mut x, mut y) = (lex.num(), lex.num(), lex.num(), lex.num());
                    if rel {
                        x1 += cx;
                        y1 += cy;
                        x += cx;
                        y += cy;
                    }
                    pb.quad_to(x1, y1, x, y);
                    cx = x;
                    cy = y;
                    last_quad = Some((x1, y1));
                    last_cubic = None;
                }
            }
            b'T' => {
                while lex.has_num() {
                    let (mut x, mut y) = (lex.num(), lex.num());
                    if rel {
                        x += cx;
                        y += cy;
                    }
                    let (x1, y1) = match last_quad {
                        Some((px, py)) => (2.0 * cx - px, 2.0 * cy - py),
                        None => (cx, cy),
                    };
                    pb.quad_to(x1, y1, x, y);
                    cx = x;
                    cy = y;
                    last_quad = Some((x1, y1));
                    last_cubic = None;
                }
            }
            b'A' => {
                while lex.has_num() {
                    let rx = lex.num();
                    let ry = lex.num();
                    let rot = lex.num();
                    let large = lex.flag();
                    let sweep = lex.flag();
                    let mut x = lex.num();
                    let mut y = lex.num();
                    if rel {
                        x += cx;
                        y += cy;
                    }
                    arc_to(pb, cx, cy, rx, ry, rot, large, sweep, x, y);
                    cx = x;
                    cy = y;
                }
                last_cubic = None;
                last_quad = None;
            }
            b'Z' => {
                pb.close();
                cx = sx;
                cy = sy;
                last_cubic = None;
                last_quad = None;
            }
            _ => break,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn arc_to(
    pb: &mut PathBuilder,
    x1: f32,
    y1: f32,
    rx: f32,
    ry: f32,
    rot_deg: f32,
    large: bool,
    sweep: bool,
    x2: f32,
    y2: f32,
) {
    if (x1 - x2).abs() < 1e-4 && (y1 - y2).abs() < 1e-4 {
        return;
    }
    let mut rx = rx.abs();
    let mut ry = ry.abs();
    if rx < 1e-6 || ry < 1e-6 {
        pb.line_to(x2, y2);
        return;
    }
    let phi = rot_deg.to_radians();
    let (sp, cp) = phi.sin_cos();
    let dx = (x1 - x2) / 2.0;
    let dy = (y1 - y2) / 2.0;
    let x1p = cp * dx + sp * dy;
    let y1p = -sp * dx + cp * dy;
    let lambda = (x1p * x1p) / (rx * rx) + (y1p * y1p) / (ry * ry);
    if lambda > 1.0 {
        let k = lambda.sqrt();
        rx *= k;
        ry *= k;
    }
    let rx2 = rx * rx;
    let ry2 = ry * ry;
    let num = (rx2 * ry2 - rx2 * y1p * y1p - ry2 * x1p * x1p).max(0.0);
    let den = rx2 * y1p * y1p + ry2 * x1p * x1p;
    let coef = if den > 1e-12 { (num / den).sqrt() } else { 0.0 } * if large != sweep { 1.0 } else { -1.0 };
    let cxp = coef * rx * y1p / ry;
    let cyp = -coef * ry * x1p / rx;
    let cx = cp * cxp - sp * cyp + (x1 + x2) / 2.0;
    let cy = sp * cxp + cp * cyp + (y1 + y2) / 2.0;
    let ux = (x1p - cxp) / rx;
    let uy = (y1p - cyp) / ry;
    let vx = (-x1p - cxp) / rx;
    let vy = (-y1p - cyp) / ry;
    let mut t1 = uy.atan2(ux);
    let mut dt = (ux * vy - uy * vx).atan2(ux * vx + uy * vy);
    if !sweep && dt > 0.0 {
        dt -= std::f32::consts::TAU;
    } else if sweep && dt < 0.0 {
        dt += std::f32::consts::TAU;
    }
    let n = (dt.abs() / std::f32::consts::FRAC_PI_2).ceil().max(1.0) as usize;
    let delta = dt / n as f32;
    let k = 4.0 / 3.0 * (delta / 4.0).tan();
    let pt = |t: f32| -> (f32, f32) {
        let (st, ct) = t.sin_cos();
        (cx + rx * ct * cp - ry * st * sp, cy + rx * ct * sp + ry * st * cp)
    };
    let dpt = |t: f32| -> (f32, f32) {
        let (st, ct) = t.sin_cos();
        (-rx * st * cp - ry * ct * sp, -rx * st * sp + ry * ct * cp)
    };
    for _ in 0..n {
        let t2 = t1 + delta;
        let (ax, ay) = pt(t1);
        let (bx, by) = pt(t2);
        let (adx, ady) = dpt(t1);
        let (bdx, bdy) = dpt(t2);
        pb.cubic_to(ax + k * adx, ay + k * ady, bx - k * bdx, by - k * bdy, bx, by);
        t1 = t2;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_icon_parses_and_draws() {
        let names = [
            "house", "lock", "speaker.plus", "speaker.minus", "speaker.slash", "sun.max", "sun.min",
            "waveform", "button.programmable", "camera", "unlock", "clip", "settings", "minimize", "close",
            "drag",
        ];
        for name in names {
            let mut pix = Pixmap::new(64, 64).unwrap();
            draw(&mut pix, name, 15.0, 15.0, 34.0, 1.9, Color::from_rgba8(17, 17, 17, 255));
            let inked = pix.data().as_chunks::<4>().0.iter().filter(|p| p[3] > 0).count();
            assert!(inked > 10, "{name} drew {inked} pixels");
        }
    }

    #[test]
    fn compact_arc_syntax_parses() {
        let mut pb = PathBuilder::new();
        parse_path("M8.5 11V8a3.5 3.5 0 0 1 6.8-1.2", &mut pb);
        assert!(pb.finish().is_some());
    }
}
