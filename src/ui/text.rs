//! Text shaping and rasterisation on top of `cosmic-text` + `swash`, drawn
//! straight into a premultiplied RGBA `tiny-skia` pixmap.

use std::collections::{HashMap, HashSet};

use cosmic_text::{Align as CAlign, Attrs, Buffer, Family, FontSystem, Metrics, Shaping, SwashCache, Weight, Wrap};
use tiny_skia::Pixmap;

type Glyph = (i32, i32, cosmic_text::CacheKey, cosmic_text::Color);
type RunGlyphs = (f32, Vec<Glyph>);

const SANS_CANDIDATES: &[&str] = &[
    "Segoe UI Variable Display",
    "Segoe UI Variable Text",
    "Segoe UI",
    "Arial",
];
const MONO_CANDIDATES: &[&str] = &["Cascadia Code", "Consolas", "Courier New"];

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Span {
    pub text: String,
    pub weight: u16,
    pub rgba: [u8; 4],
    pub mono: bool,
}

impl Span {
    pub fn new(text: impl Into<String>, weight: u16, rgba: [u8; 4]) -> Self {
        Self {
            text: text.into(),
            weight,
            rgba,
            mono: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Align {
    Left,
    Center,
}

impl Align {
    fn cosmic(self) -> CAlign {
        match self {
            Align::Left => CAlign::Left,
            Align::Center => CAlign::Center,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct TextKey {
    spans: Vec<Span>,
    size: u32,
    line_height: u32,
    max_width: Option<u32>,
    align: Align,
}

pub struct TextEngine {
    font_system: FontSystem,
    swash: SwashCache,
    cache: HashMap<TextKey, CachedText>,
}

struct CachedText {
    buffer: Buffer,
    width: f32,
    height: f32,
}

#[derive(Clone, Debug)]
pub struct TextSpec {
    pub spans: Vec<Span>,
    pub size: f32,
    pub line_height: f32,
    pub max_width: Option<f32>,
    pub align: Align,
}

impl TextSpec {
    pub fn single(text: impl Into<String>, size: f32, weight: u16, rgba: [u8; 4], line_height: f32) -> Self {
        Self {
            spans: vec![Span::new(text, weight, rgba)],
            size,
            line_height,
            max_width: None,
            align: Align::Left,
        }
    }

    pub fn rich(spans: Vec<Span>, size: f32, line_height: f32) -> Self {
        Self {
            spans,
            size,
            line_height,
            max_width: None,
            align: Align::Left,
        }
    }

    pub fn wrap(mut self, width: f32) -> Self {
        self.max_width = Some(width);
        self
    }

    pub fn align(mut self, align: Align) -> Self {
        self.align = align;
        self
    }
}

impl TextEngine {
    pub fn new() -> Self {
        let mut font_system = FontSystem::new();
        let available: HashSet<String> = font_system
            .db()
            .faces()
            .flat_map(|f| f.families.iter().map(|(name, _)| name.to_lowercase()))
            .collect();
        if let Some(name) = SANS_CANDIDATES
            .iter()
            .find(|n| available.contains(&n.to_lowercase()))
        {
            font_system.db_mut().set_sans_serif_family(*name);
        }
        if let Some(name) = MONO_CANDIDATES
            .iter()
            .find(|n| available.contains(&n.to_lowercase()))
        {
            font_system.db_mut().set_monospace_family(*name);
        }
        Self {
            font_system,
            swash: SwashCache::new(),
            cache: HashMap::new(),
        }
    }

    fn key(spec: &TextSpec) -> TextKey {
        TextKey {
            spans: spec.spans.clone(),
            size: spec.size.to_bits(),
            line_height: spec.line_height.to_bits(),
            max_width: spec.max_width.map(f32::to_bits),
            align: spec.align,
        }
    }

    fn ensure(&mut self, spec: &TextSpec) -> (TextKey, f32, f32) {
        let key = Self::key(spec);
        if let Some(cached) = self.cache.get(&key) {
            return (key, cached.width, cached.height);
        }
        if self.cache.len() > 768 {
            self.cache.clear();
        }
        let metrics = Metrics::new(spec.size, spec.line_height);
        let mut buffer = Buffer::new(&mut self.font_system, metrics);
        buffer.set_wrap(&mut self.font_system, Wrap::WordOrGlyph);
        buffer.set_size(&mut self.font_system, spec.max_width, None);
        let default_color = spec
            .spans
            .first()
            .map(|s| to_cosmic(s.rgba))
            .unwrap_or(cosmic_text::Color::rgb(0, 0, 0));
        let attrs = Attrs::new().color(default_color);
        if spec.spans.len() <= 1 {
            let text = spec.spans.first().map(|s| s.text.as_str()).unwrap_or("");
            let mut first = attrs;
            if let Some(s) = spec.spans.first() {
                first = first
                    .weight(Weight(s.weight))
                    .family(if s.mono { Family::Monospace } else { Family::SansSerif });
            }
            buffer.set_text(&mut self.font_system, text, first, Shaping::Advanced);
        } else {
            let spans: Vec<(String, Attrs)> = spec
                .spans
                .iter()
                .map(|s| {
                    let a = Attrs::new()
                        .color(to_cosmic(s.rgba))
                        .weight(Weight(s.weight))
                        .family(if s.mono { Family::Monospace } else { Family::SansSerif });
                    (s.text.clone(), a)
                })
                .collect();
            let borrowed: Vec<(&str, Attrs)> = spans.iter().map(|(t, a)| (t.as_str(), *a)).collect();
            buffer.set_rich_text(&mut self.font_system, borrowed, attrs, Shaping::Advanced);
        }
        for line in buffer.lines.iter_mut() {
            line.set_align(Some(spec.align.cosmic()));
        }
        // `set_align` invalidates the cached layout; relayout before reading runs.
        buffer.shape_until_scroll(&mut self.font_system, false);
        let mut width: f32 = 0.0;
        let mut height: f32 = 0.0;
        for run in buffer.layout_runs() {
            width = width.max(run.line_w);
            height = height.max(run.line_top + run.line_height);
        }
        let height = if height <= 0.0 { spec.line_height } else { height };
        self.cache.insert(
            key.clone(),
            CachedText {
                buffer,
                width,
                height,
            },
        );
        (key, width, height)
    }

    pub fn measure(&mut self, spec: &TextSpec) -> (f32, f32) {
        let (_, w, h) = self.ensure(spec);
        (w, h)
    }

    /// Draws the text block with its top-left at `(x, y)`. Returns its size.
    pub fn draw(&mut self, pixmap: &mut Pixmap, spec: &TextSpec, x: f32, y: f32) -> (f32, f32) {
        self.draw_clipped(pixmap, spec, x, y, None)
    }

    /// Draws the text block clipped to `clip` (`[left, top, right, bottom]` in
    /// pixmap pixels). Returns the unclipped layout size.
    pub fn draw_clipped(
        &mut self,
        pixmap: &mut Pixmap,
        spec: &TextSpec,
        x: f32,
        y: f32,
        clip: Option<[i32; 4]>,
    ) -> (f32, f32) {
        let (key, width, height) = self.ensure(spec);
        let Some(cached) = self.cache.remove(&key) else {
            return (width, height);
        };
        let ox = x.round() as i32;
        let oy = y.round() as i32;
        let runs: Vec<RunGlyphs> = cached
            .buffer
            .layout_runs()
            .map(|run| {
                let line_origin = run.line_y;
                let glyphs = run
                    .glyphs
                    .iter()
                    .map(|g| {
                        let pg = g.physical((0.0, 0.0), 1.0);
                        let color = g.color_opt.unwrap_or(cosmic_text::Color::rgb(0, 0, 0));
                        (pg.x, pg.y, pg.cache_key, color)
                    })
                    .collect();
                (line_origin, glyphs)
            })
            .collect();
        for (line_origin, glyphs) in runs {
            let base_y = oy + line_origin.round() as i32;
            for (gx, gy, cache_key, color) in glyphs {
                let color_alpha = color.a();
                if color_alpha == 0 {
                    continue;
                }
                self.swash.with_pixels(
                    &mut self.font_system,
                    cache_key,
                    color,
                    |px, py, pixel| {
                        let a = (pixel.a() as u32 * color_alpha as u32 + 127) / 255;
                        if a > 0 {
                            blend_pixel(
                                pixmap,
                                ox + gx + px,
                                base_y + gy + py,
                                pixel.r(),
                                pixel.g(),
                                pixel.b(),
                                a as u8,
                                clip,
                            );
                        }
                    },
                );
            }
        }
        self.cache.insert(key, cached);
        (width, height)
    }

    /// Truncates a single-line string with an ellipsis so it fits `max_width`.
    pub fn fit_single_line(
        &mut self,
        text: &str,
        size: f32,
        weight: u16,
        rgba: [u8; 4],
        line_height: f32,
        max_width: f32,
    ) -> String {
        let spec = TextSpec::single(text.to_string(), size, weight, rgba, line_height);
        let (w, _) = self.measure(&spec);
        if w <= max_width {
            return text.to_string();
        }
        let chars: Vec<char> = text.chars().collect();
        let mut lo = 0usize;
        let mut hi = chars.len();
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            let candidate: String = chars[..mid].iter().collect::<String>() + "…";
            let spec = TextSpec::single(candidate, size, weight, rgba, line_height);
            let (w, _) = self.measure(&spec);
            if w <= max_width {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        if lo == 0 {
            return "…".to_string();
        }
        chars[..lo].iter().collect::<String>() + "…"
    }
}

fn to_cosmic(rgba: [u8; 4]) -> cosmic_text::Color {
    cosmic_text::Color::rgba(rgba[0], rgba[1], rgba[2], rgba[3])
}

/// Source-over blend of an opaque colour with coverage `a` (0..=255) into a
/// premultiplied RGBA pixmap. `clip` is `[left, top, right, bottom)`.
#[allow(clippy::too_many_arguments)]
fn blend_pixel(
    pixmap: &mut Pixmap,
    px: i32,
    py: i32,
    sr: u8,
    sg: u8,
    sb: u8,
    sa: u8,
    clip: Option<[i32; 4]>,
) {
    let pw = pixmap.width() as i32;
    let ph = pixmap.height() as i32;
    if px < 0 || py < 0 || px >= pw || py >= ph || sa == 0 {
        return;
    }
    if let Some([left, top, right, bottom]) = clip {
        if px < left || py < top || px >= right || py >= bottom {
            return;
        }
    }
    let idx = ((py * pw + px) * 4) as usize;
    let data = pixmap.data_mut();
    let a = sa as u32;
    let inv = 255 - a;
    let dr = data[idx] as u32;
    let dg = data[idx + 1] as u32;
    let db = data[idx + 2] as u32;
    let da = data[idx + 3] as u32;
    data[idx] = ((sr as u32 * a + dr * inv + 127) / 255).min(255) as u8;
    data[idx + 1] = ((sg as u32 * a + dg * inv + 127) / 255).min(255) as u8;
    data[idx + 2] = ((sb as u32 * a + db * inv + 127) / 255).min(255) as u8;
    data[idx + 3] = (a + (da * inv + 127) / 255).min(255) as u8;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shapes_and_measures_text() {
        let mut te = TextEngine::new();
        let spec = TextSpec::single("Hello iPhone", 40.0, 600, [0, 0, 0, 255], 48.0);
        let (w, h) = te.measure(&spec);
        assert!(w > 50.0 && w < 400.0, "unexpected width {w}");
        assert!((40.0..=60.0).contains(&h), "unexpected height {h}");

        let mut pix = Pixmap::new(400, 80).unwrap();
        te.draw(&mut pix, &spec, 10.0, 10.0);
        let inked = pix.data().as_chunks::<4>().0.iter().filter(|p| p[3] > 0).count();
        assert!(inked > 50, "expected glyph pixels, got {inked}");
    }

    #[test]
    fn wraps_and_truncates() {
        let mut te = TextEngine::new();
        let long = "Hubungkan iPhone lewat kabel USB untuk pairing, Developer Mode, Tailscale, dan auto unlock.";
        let spec = TextSpec::single(long, 30.0, 400, [255, 255, 255, 255], 43.5)
            .wrap(300.0)
            .align(Align::Center);
        let (w, h) = te.measure(&spec);
        assert!(w <= 300.0);
        assert!(h > 80.0, "expected multiple lines, got {h}");
        let fitted = te.fit_single_line("Nama perangkat yang sangat panjang sekali", 28.0, 500, [0, 0, 0, 255], 36.0, 200.0);
        assert!(fitted.ends_with('…'));
        let (fw, _) = te.measure(&TextSpec::single(fitted, 28.0, 500, [0, 0, 0, 255], 36.0));
        assert!(fw <= 200.0);
    }
}
