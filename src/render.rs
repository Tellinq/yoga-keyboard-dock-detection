//! Software rendering of our surfaces: shapes via tiny-skia, text via fontdue with system fonts
//! found through fontconfig. Everything is specified in logical pixels and rendered at the
//! output's scale.

use std::{cell::RefCell, collections::HashMap, process::Command, rc::Rc};

use fontdue::{Font, FontSettings, Metrics};
use tiny_skia::{BlendMode, FillRule, Paint, PathBuilder, Pixmap, PremultipliedColorU8, Transform};

use crate::layout::Rect;

/// Straight (non-premultiplied) RGBA.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgba(pub u8, pub u8, pub u8, pub u8);

impl Rgba {
    pub const fn with_alpha(self, alpha: u8) -> Self {
        Self(self.0, self.1, self.2, alpha)
    }
}

type Glyph = Rc<(Metrics, Vec<u8>)>;

const MAX_CACHED_GLYPHS: usize = 4096;

pub struct Fonts {
    primary: Font,
    /// For symbols (arrows, ⌫, ⇧, ↵) the primary font lacks.
    fallback: Option<Font>,
    /// Rasterized glyphs by character and pixel size; labels are redrawn often.
    glyphs: RefCell<HashMap<(char, u32), Glyph>>,
}

impl Fonts {
    pub fn load() -> Option<Self> {
        let primary = load_font("sans-serif:weight=medium")?;
        let fallback = load_font("sans-serif:charset=232b 21e7 21b5 2190 2191 2192 2193 26a0 2715");
        Some(Self {
            primary,
            fallback,
            glyphs: RefCell::default(),
        })
    }

    fn glyph(&self, c: char, px: f32) -> Glyph {
        let mut glyphs = self.glyphs.borrow_mut();
        // Resizing a keyboard asks for a new size every frame; don't keep them all.
        if glyphs.len() > MAX_CACHED_GLYPHS {
            glyphs.clear();
        }
        glyphs
            .entry((c, px.to_bits()))
            .or_insert_with(|| Rc::new(self.for_char(c).rasterize(c, px)))
            .clone()
    }

    fn for_char(&self, c: char) -> &Font {
        match &self.fallback {
            Some(fallback)
                if self.primary.lookup_glyph_index(c) == 0
                    && fallback.lookup_glyph_index(c) != 0 =>
            {
                fallback
            }
            _ => &self.primary,
        }
    }
}

fn load_font(pattern: &str) -> Option<Font> {
    let output = Command::new("fc-match")
        .args(["-f", "%{file}", pattern])
        .output()
        .ok()?;
    let path = String::from_utf8(output.stdout).ok()?;
    let data = std::fs::read(path.trim()).ok()?;
    Font::from_bytes(data, FontSettings::default()).ok()
}

pub struct Painter {
    pixmap: Pixmap,
    scale: f32,
}

impl Painter {
    /// A transparent canvas of the given logical size.
    pub fn new(size: (u32, u32), scale: i32) -> Option<Self> {
        let scale = scale.max(1);
        let pixmap = Pixmap::new(size.0 * scale as u32, size.1 * scale as u32)?;
        Some(Self {
            pixmap,
            scale: scale as f32,
        })
    }

    pub fn pixel_size(&self) -> (u32, u32) {
        (self.pixmap.width(), self.pixmap.height())
    }

    pub fn fill(&mut self, color: Rgba) {
        self.pixmap.fill(to_color(color));
    }

    /// Fills the whole canvas as a rectangle with rounded corners. Much faster than
    /// [`Self::round_rect`] for a translucent color: the bulk is a plain fill, and only the
    /// corners are rasterized.
    pub fn fill_rounded(&mut self, radius: f64, color: Rgba) {
        self.fill(color);
        let width = self.pixmap.width() as f64 / self.scale as f64;
        let height = self.pixmap.height() as f64 / self.scale as f64;
        let r = radius.min(width / 2.0).min(height / 2.0);
        for (x, y) in [
            (0.0, 0.0),
            (width - r, 0.0),
            (0.0, height - r),
            (width - r, height - r),
        ] {
            self.clear_rect(Rect { x, y, w: r, h: r }, Rgba(0, 0, 0, 0));
            // A circle whose quarter fills the cleared corner. Elsewhere it only covers pixels
            // that already have this color, which the Source blend leaves unchanged.
            let circle = Rect {
                x: if x == 0.0 { 0.0 } else { width - 2.0 * r },
                y: if y == 0.0 { 0.0 } else { height - 2.0 * r },
                w: 2.0 * r,
                h: 2.0 * r,
            };
            self.shape(circle, r, color, BlendMode::Source);
        }
    }

    pub fn rect(&mut self, rect: Rect, color: Rgba) {
        self.round_rect(rect, 0.0, color);
    }

    /// Replaces the pixels in `rect` with `color` instead of blending over them.
    pub fn clear_rect(&mut self, rect: Rect, color: Rgba) {
        self.shape(rect, 0.0, color, BlendMode::Source);
    }

    pub fn round_rect(&mut self, rect: Rect, radius: f64, color: Rgba) {
        self.shape(rect, radius, color, BlendMode::SourceOver);
    }

    fn shape(&mut self, rect: Rect, radius: f64, color: Rgba, blend_mode: BlendMode) {
        if rect.w <= 0.0 || rect.h <= 0.0 {
            return;
        }
        let (x, y, w, h) = (rect.x as f32, rect.y as f32, rect.w as f32, rect.h as f32);
        let r = (radius as f32).min(w / 2.0).min(h / 2.0).max(0.0);
        // Cubic Bézier approximation of a quarter circle.
        let k = r * 0.552_284_8;
        let mut pb = PathBuilder::new();
        pb.move_to(x + r, y);
        pb.line_to(x + w - r, y);
        pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
        pb.line_to(x + w, y + h - r);
        pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
        pb.line_to(x + r, y + h);
        pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
        pb.line_to(x, y + r);
        pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
        pb.close();
        let Some(path) = pb.finish() else { return };

        let mut paint = Paint::default();
        paint.set_color(to_color(color));
        paint.anti_alias = true;
        paint.blend_mode = blend_mode;
        self.pixmap.fill_path(
            &path,
            &paint,
            FillRule::Winding,
            Transform::from_scale(self.scale, self.scale),
            None,
        );
    }

    /// One logical pixel wide outline just inside `rect`.
    pub fn outline(&mut self, rect: Rect, color: Rgba) {
        let Rect { x, y, w, h } = rect;
        self.rect(Rect { x, y, w, h: 1.0 }, color);
        self.rect(
            Rect {
                x,
                y: y + h - 1.0,
                w,
                h: 1.0,
            },
            color,
        );
        self.rect(Rect { x, y, w: 1.0, h }, color);
        self.rect(
            Rect {
                x: x + w - 1.0,
                y,
                w: 1.0,
                h,
            },
            color,
        );
    }

    /// Draws `text` centered in `rect` at `size` logical px.
    pub fn text(&mut self, fonts: &Fonts, text: &str, rect: Rect, size: f64, color: Rgba) {
        // Whole pixel sizes, so nearby sizes (as while resizing) share cached glyphs.
        let px = (size as f32 * self.scale).round().max(1.0);
        let Some(line) = fonts.primary.horizontal_line_metrics(px) else {
            return;
        };
        let glyphs: Vec<Glyph> = text.chars().map(|c| fonts.glyph(c, px)).collect();
        let width: f32 = glyphs.iter().map(|glyph| glyph.0.advance_width).sum();
        let center_x = (rect.x + rect.w / 2.0) as f32 * self.scale;
        let center_y = (rect.y + rect.h / 2.0) as f32 * self.scale;
        let mut pen_x = center_x - width / 2.0;
        let baseline = (center_y + (line.ascent + line.descent) / 2.0).round() as i32;

        for glyph in glyphs {
            let (metrics, coverage) = &*glyph;
            let left = pen_x.round() as i32 + metrics.xmin;
            let top = baseline - metrics.ymin - metrics.height as i32;
            for (row, line) in coverage.chunks(metrics.width.max(1)).enumerate() {
                for (col, &alpha) in line.iter().enumerate() {
                    if alpha > 0 {
                        self.blend(left + col as i32, top + row as i32, color, alpha);
                    }
                }
            }
            pen_x += metrics.advance_width;
        }
    }

    fn blend(&mut self, x: i32, y: i32, color: Rgba, coverage: u8) {
        let (width, height) = (self.pixmap.width() as i32, self.pixmap.height() as i32);
        if x < 0 || y < 0 || x >= width || y >= height {
            return;
        }
        let alpha = color.3 as u32 * coverage as u32 / 255;
        let premul = |c: u8| (c as u32 * alpha / 255) as u8;
        let index = (y * width + x) as usize;
        let dst = self.pixmap.pixels_mut()[index];
        let over = |s: u8, d: u8| s.saturating_add((d as u32 * (255 - alpha) / 255) as u8);
        let out = PremultipliedColorU8::from_rgba(
            over(premul(color.0), dst.red()),
            over(premul(color.1), dst.green()),
            over(premul(color.2), dst.blue()),
            over(alpha as u8, dst.alpha()),
        );
        if let Some(out) = out {
            self.pixmap.pixels_mut()[index] = out;
        }
    }

    /// Copies the canvas into a `wl_shm` ARGB8888 buffer of the same size.
    pub fn write_argb(&self, dst: &mut [u8]) {
        to_argb(self.pixmap.data(), dst);
    }

    /// Copies only the pixels under `rect` (logical) into a buffer of the same size.
    pub fn write_argb_region(&self, dst: &mut [u8], rect: Rect) {
        let (width, height) = (self.pixmap.width() as i32, self.pixmap.height() as i32);
        let (x, y, w, h) = self.pixel_rect(rect);
        let (x0, y0) = (x.clamp(0, width), y.clamp(0, height));
        let (x1, y1) = ((x + w).clamp(0, width), (y + h).clamp(0, height));
        let src = self.pixmap.data();
        let stride = width as usize * 4;
        for row in y0 as usize..y1 as usize {
            let span = row * stride + x0 as usize * 4..row * stride + x1 as usize * 4;
            to_argb(&src[span.clone()], &mut dst[span]);
        }
    }

    /// The pixel rect `(x, y, w, h)` covering a logical rect, for damage tracking.
    pub fn pixel_rect(&self, rect: Rect) -> (i32, i32, i32, i32) {
        let scale = self.scale as f64;
        let x0 = (rect.x * scale).floor() as i32;
        let y0 = (rect.y * scale).floor() as i32;
        let x1 = ((rect.x + rect.w) * scale).ceil() as i32;
        let y1 = ((rect.y + rect.h) * scale).ceil() as i32;
        (x0, y0, x1 - x0, y1 - y0)
    }
}

/// tiny-skia's premultiplied RGBA to `wl_shm` ARGB8888 (premultiplied, little endian BGRA).
fn to_argb(src: &[u8], dst: &mut [u8]) {
    for (src, dst) in src.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
        // Swap the red and blue bytes.
        let rgba = u32::from_le_bytes([src[0], src[1], src[2], src[3]]);
        let bgra = (rgba & 0xff00_ff00) | ((rgba >> 16) & 0xff) | ((rgba & 0xff) << 16);
        dst.copy_from_slice(&bgra.to_le_bytes());
    }
}

fn to_color(Rgba(r, g, b, a): Rgba) -> tiny_skia::Color {
    tiny_skia::Color::from_rgba8(r, g, b, a)
}
