//! Painting primitives and design-to-window coordinate mapping shared by the
//! renderer modules. Everything paints into premultiplied RGBA `tiny-skia`
//! pixmaps in window pixels.

use tiny_skia::{
    Color, FillRule, GradientStop, LineCap, LineJoin, LinearGradient, Mask, Paint, Path,
    PathBuilder, Pixmap, RadialGradient, Rect, SpreadMode, Stroke, Transform,
};

/// Uniform design-frame transform: `window = design * s + (tx, ty)`.
#[derive(Clone, Copy, Debug)]
pub struct Ctx {
    pub s: f32,
    pub tx: f32,
    pub ty: f32,
}

impl Ctx {
    pub fn x(&self, d: f32) -> f32 {
        self.tx + d * self.s
    }
    pub fn y(&self, d: f32) -> f32 {
        self.ty + d * self.s
    }
    pub fn l(&self, d: f32) -> f32 {
        d * self.s
    }
    /// Design-space rect converted to window pixels.
    pub fn r(&self, x: f32, y: f32, w: f32, h: f32) -> Rect {
        rect(self.x(x), self.y(y), self.l(w), self.l(h))
    }
}

pub fn color(rgba: [u8; 4]) -> Color {
    Color::from_rgba8(rgba[0], rgba[1], rgba[2], rgba[3])
}

pub fn rgb(r: u8, g: u8, b: u8) -> Color {
    Color::from_rgba8(r, g, b, 255)
}

pub fn rect(x: f32, y: f32, w: f32, h: f32) -> Rect {
    Rect::from_xywh(x, y, w, h).unwrap_or_else(|| Rect::from_xywh(0.0, 0.0, 0.0, 0.0).unwrap())
}

pub fn rect_ltrb(l: f32, t: f32, r: f32, b: f32) -> Rect {
    Rect::from_ltrb(l, t, r.max(l), b.max(t)).unwrap_or_else(|| rect(l, t, 0.0, 0.0))
}

/// Rounded-rectangle path in window pixels.
pub fn rr_path(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Path {
    let w = w.max(0.001);
    let h = h.max(0.001);
    let r = radius.clamp(0.0, w / 2.0).clamp(0.0, h / 2.0);
    let mut pb = PathBuilder::new();
    let (l, t, rt, b) = (x, y, x + w, y + h);
    if r <= 0.01 {
        pb.move_to(l, t);
        pb.line_to(rt, t);
        pb.line_to(rt, b);
        pb.line_to(l, b);
        pb.close();
        return pb.finish().unwrap_or_else(|| PathBuilder::new().finish().unwrap_or_default_path());
    }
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
    pb.finish().unwrap_or_else(|| PathBuilder::new().finish().unwrap_or_default_path())
}

trait EmptyPath {
    fn unwrap_or_default_path(self) -> Path;
}

impl EmptyPath for Option<Path> {
    fn unwrap_or_default_path(self) -> Path {
        // A zero-length move is a valid empty path.
        let mut pb = PathBuilder::new();
        pb.move_to(0.0, 0.0);
        self.unwrap_or_else(|| pb.finish().expect("empty path"))
    }
}

pub fn rr_mask(w: u32, h: u32, x: f32, y: f32, rw: f32, rh: f32, radius: f32) -> Option<Mask> {
    let mut mask = Mask::new(w, h)?;
    let path = rr_path(x, y, rw, rh, radius);
    mask.fill_path(&path, FillRule::Winding, true, Transform::identity());
    Some(mask)
}

pub fn solid_paint(c: Color) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color(c);
    p.anti_alias = true;
    p
}

pub fn fill_path(pixmap: &mut Pixmap, path: &Path, c: Color) {
    let p = solid_paint(c);
    pixmap.fill_path(path, &p, FillRule::Winding, Transform::identity(), None);
}

pub fn stroke_path(pixmap: &mut Pixmap, path: &Path, c: Color, width: f32, cap: LineCap) {
    let p = solid_paint(c);
    let stroke = Stroke {
        width,
        line_cap: cap,
        line_join: LineJoin::Round,
        ..Default::default()
    };
    pixmap.stroke_path(path, &p, &stroke, Transform::identity(), None);
}

pub fn fill_rr(pixmap: &mut Pixmap, r: Rect, radius: f32, c: Color) {
    let path = rr_path(r.left(), r.top(), r.width(), r.height(), radius);
    fill_path(pixmap, &path, c);
}

pub fn stroke_rr(pixmap: &mut Pixmap, r: Rect, radius: f32, c: Color, width: f32) {
    let inset = width / 2.0;
    let path = rr_path(
        r.left() + inset,
        r.top() + inset,
        (r.width() - width).max(0.0),
        (r.height() - width).max(0.0),
        (radius - inset).max(0.0),
    );
    stroke_path(pixmap, &path, c, width, LineCap::Butt);
}

fn stops(list: &[(f32, [u8; 4])]) -> Vec<GradientStop> {
    list.iter().map(|(pos, c)| GradientStop::new(*pos, color(*c))).collect()
}

/// Linear gradient across a rounded rect from `(x0, y0)` to `(x1, y1)` in the
/// same space as `r`.
pub fn fill_rr_linear(pixmap: &mut Pixmap, r: Rect, radius: f32, p0: (f32, f32), p1: (f32, f32), list: &[(f32, [u8; 4])]) {
    let Some(shader) = LinearGradient::new(
        tiny_skia::Point::from_xy(p0.0, p0.1),
        tiny_skia::Point::from_xy(p1.0, p1.1),
        stops(list),
        SpreadMode::Pad,
        Transform::identity(),
    ) else {
        return;
    };
    let paint = Paint {
        shader,
        anti_alias: true,
        ..Default::default()
    };
    let path = rr_path(r.left(), r.top(), r.width(), r.height(), radius);
    pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
}

/// CSS `linear-gradient(180deg, ...)` over a rounded rect (top to bottom).
pub fn fill_rr_vgrad(pixmap: &mut Pixmap, r: Rect, radius: f32, list: &[(f32, [u8; 4])]) {
    fill_rr_linear(pixmap, r, radius, (r.left(), r.top()), (r.left(), r.bottom()), list);
}

/// CSS `linear-gradient(<deg>, ...)` over a rect (0deg = to top, 90deg = to right).
pub fn fill_rr_anglegrad(pixmap: &mut Pixmap, r: Rect, radius: f32, deg: f32, list: &[(f32, [u8; 4])]) {
    // CSS gradient line length for the rect, direction unit vector.
    let rad = deg.to_radians();
    let (ux, uy) = (rad.sin(), -rad.cos());
    let half = (r.width() * ux.abs() + r.height() * uy.abs()) / 2.0;
    let cx = r.left() + r.width() / 2.0;
    let cy = r.top() + r.height() / 2.0;
    fill_rr_linear(pixmap, r, radius, (cx - ux * half, cy - uy * half), (cx + ux * half, cy + uy * half), list);
}

/// Soft drop shadow built from stacked expanding rounded rects (no blur in
/// tiny-skia). Spread is in the same pixels as `r`.
pub fn shadow_rr(pixmap: &mut Pixmap, r: Rect, radius: f32, blur: f32, offset_y: f32, c: Color) {
    const LAYERS: usize = 8;
    let base_alpha = c.alpha();
    for i in 0..LAYERS {
        let t = (i as f32 + 0.6) / LAYERS as f32;
        let grow = blur * 0.55 * t;
        let layer = rect_ltrb(
            r.left() - grow,
            r.top() - grow + offset_y,
            r.right() + grow,
            r.bottom() + grow + offset_y,
        );
        // Repeating a uniform layer pre-blends towards the core; the outer
        // layers stay sparse so the edge fades.
        let a = base_alpha * 0.20;
        let mut cc = c;
        cc.set_alpha(a);
        fill_rr(pixmap, layer, radius + grow, cc);
    }
}

/// Radial glow behind the overlay orb.
pub fn glow_rr(pixmap: &mut Pixmap, r: Rect, radius: f32, spread: f32, c: Color) {
    const LAYERS: usize = 10;
    for i in 0..LAYERS {
        let t = 1.0 - i as f32 / LAYERS as f32;
        let grow = spread * t;
        let layer = rect_ltrb(r.left() - grow, r.top() - grow, r.right() + grow, r.bottom() + grow);
        let mut cc = c;
        cc.set_alpha(c.alpha() * 0.055);
        fill_rr(pixmap, layer, radius + grow, cc);
    }
}

/// Highlights the top inner edge of a rounded rect (CSS `inset 0 Npx 0`).
pub fn inner_top_highlight(pixmap: &mut Pixmap, r: Rect, radius: f32, height: f32, c: Color) {
    let (w, h) = (pixmap.width(), pixmap.height());
    let Some(mask) = rr_mask(w, h, r.left(), r.top(), r.width(), r.height(), radius) else {
        return;
    };
    let strip = rect_ltrb(r.left(), r.top(), r.right(), r.top() + height);
    let p = solid_paint(c);
    pixmap.fill_rect(strip, &p, Transform::identity(), Some(&mask));
}

pub fn inner_bottom_highlight(pixmap: &mut Pixmap, r: Rect, radius: f32, height: f32, c: Color) {
    let (w, h) = (pixmap.width(), pixmap.height());
    let Some(mask) = rr_mask(w, h, r.left(), r.top(), r.width(), r.height(), radius) else {
        return;
    };
    let strip = rect_ltrb(r.left(), r.bottom() - height, r.right(), r.bottom());
    let p = solid_paint(c);
    pixmap.fill_rect(strip, &p, Transform::identity(), Some(&mask));
}

/// Radial gradient inside a rounded rect using a gradient-space transform
/// `scale(rx, ry)` then translate to `(cx, cy)`.
#[allow(clippy::too_many_arguments)]
pub fn fill_rr_radial(
    pixmap: &mut Pixmap,
    r: Rect,
    radius: f32,
    cx: f32,
    cy: f32,
    rx: f32,
    ry: f32,
    tx0: f32,
    ty0: f32,
    tx1: f32,
    ty1: f32,
    radius_in_space: f32,
    list: &[(f32, [u8; 4])],
) {
    let transform = Transform::from_scale(rx, ry).post_translate(cx, cy);
    let Some(shader) = RadialGradient::new(
        tiny_skia::Point::from_xy(tx0, ty0),
        tiny_skia::Point::from_xy(tx1, ty1),
        radius_in_space,
        stops(list),
        SpreadMode::Pad,
        transform,
    ) else {
        return;
    };
    let paint = Paint {
        shader,
        anti_alias: true,
        ..Default::default()
    };
    let path = rr_path(r.left(), r.top(), r.width(), r.height(), radius);
    pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
}

/// Circular radial gradient filling a rounded rect (orb).
#[allow(clippy::too_many_arguments)]
pub fn fill_rr_radial_circle(pixmap: &mut Pixmap, r: Rect, radius: f32, cx: f32, cy: f32, cy_scale: f32, grad_r: f32, list: &[(f32, [u8; 4])]) {
    let transform = Transform::from_scale(1.0, cy_scale).post_translate(cx, cy);
    let Some(shader) = RadialGradient::new(
        tiny_skia::Point::from_xy(0.0, 0.0),
        tiny_skia::Point::from_xy(0.0, 0.0),
        grad_r,
        stops(list),
        SpreadMode::Pad,
        transform,
    ) else {
        return;
    };
    let paint = Paint {
        shader,
        anti_alias: true,
        ..Default::default()
    };
    let path = rr_path(r.left(), r.top(), r.width(), r.height(), radius);
    pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
}

/// Ring arc (spinner). Angles in radians, clockwise from +X.
#[allow(clippy::too_many_arguments)]
pub fn ring_arc(pixmap: &mut Pixmap, cx: f32, cy: f32, r: f32, start: f32, sweep: f32, c: Color, width: f32) {
    let steps = 40;
    let mut pb = PathBuilder::new();
    for i in 0..=steps {
        let t = start + sweep * i as f32 / steps as f32;
        let (x, y) = (cx + r * t.cos(), cy + r * t.sin());
        if i == 0 {
            pb.move_to(x, y);
        } else {
            pb.line_to(x, y);
        }
    }
    if let Some(path) = pb.finish() {
        stroke_path(pixmap, &path, c, width, LineCap::Round);
    }
}

pub fn circle_path(cx: f32, cy: f32, r: f32) -> Option<Path> {
    PathBuilder::from_circle(cx, cy, r)
}

/// CSS `ease-out` cubic-bezier(0.22, 1, 0.36, 1) evaluated by bisection.
pub fn ease_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    bezier_y(t, 0.22, 1.0, 0.36, 1.0)
}

fn bezier_y(x: f32, p1x: f32, p1y: f32, p2x: f32, p2y: f32) -> f32 {
    let mut lo = 0.0f32;
    let mut hi = 1.0f32;
    let mut u = x;
    for _ in 0..18 {
        let bx = 3.0 * (1.0 - u) * (1.0 - u) * u * p1x + 3.0 * (1.0 - u) * u * u * p2x + u * u * u;
        if bx < x {
            lo = u;
        } else {
            hi = u;
        }
        u = (lo + hi) / 2.0;
    }
    let by = 3.0 * (1.0 - u) * (1.0 - u) * u * p1y + 3.0 * (1.0 - u) * u * u * p2y + u * u * u;
    by.clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounded_rect_clips_corners() {
        let mut pix = Pixmap::new(100, 100).unwrap();
        fill_rr(&mut pix, rect(10.0, 10.0, 80.0, 80.0), 30.0, rgb(255, 0, 0));
        let px = |x: usize, y: usize| pix.data()[(y * 100 + x) * 4 + 3];
        assert_eq!(px(12, 12), 0, "corner stays transparent");
        assert_eq!(px(50, 50), 255, "center is opaque");
        assert_eq!(px(50, 12), 255, "top edge is opaque");
    }

    #[test]
    fn ease_out_is_monotonic() {
        let mut last = -1.0;
        for i in 0..=20 {
            let v = ease_out(i as f32 / 20.0);
            assert!(v >= last);
            last = v;
        }
        assert!((ease_out(1.0) - 1.0).abs() < 1e-3);
    }
}
