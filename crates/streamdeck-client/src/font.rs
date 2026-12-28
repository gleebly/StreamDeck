//! Anti-aliased TrueType text for the launcher, the PC picker and the status cards, in pure Rust (`ab_glyph`) so the
//! client links no FreeType or SDL2_ttf: the SteamOS build stays self-contained.
//!
//! Measuring and cutting text (`measure_text`, `truncate_text`) need no SDL at all, so layouts are tested headless.
//! `FontCache` turns a (text, size, weight) into a white texture once and tints it per draw.

use crate::hud;
use ab_glyph::{Font, FontRef, GlyphId, PxScale, ScaleFont, point};
use sdl2::pixels::{Color, PixelFormatEnum};
use sdl2::rect::Rect;
use sdl2::render::{BlendMode, Canvas, RenderTarget, Texture, TextureCreator};
use sdl2::video::{Window, WindowContext};
use std::collections::HashMap;
use std::sync::OnceLock;

/// Noto Sans, SIL Open Font License 1.1 (`assets/fonts/OFL-LICENSE.txt`).
static REGULAR_TTF: &[u8] = include_bytes!("../assets/fonts/NotoSans-Regular.ttf");
static BOLD_TTF: &[u8] = include_bytes!("../assets/fonts/NotoSans-Bold.ttf");

/// Most textures a `FontCache` keeps. Past this it starts over, so scrolling a long library cannot pile up VRAM.
pub const MAX_CACHE: usize = 512;
/// Transparent columns either side of a rasterized line, for glyphs that reach a little past their advance.
const RASTER_PAD: i32 = 1;
/// Smallest and largest pixel size drawn; anything outside is clamped.
const MIN_PX: u16 = 6;
const MAX_PX: u16 = 160;
const ELLIPSIS: char = '\u{2026}';

struct Fonts {
    regular: FontRef<'static>,
    bold: FontRef<'static>,
}

/// Both faces, parsed once. `None` if the embedded files do not parse, in which case text falls back to the bitmap
/// font of `hud`.
fn fonts() -> Option<&'static Fonts> {
    static FONTS: OnceLock<Option<Fonts>> = OnceLock::new();
    FONTS
        .get_or_init(|| {
            let parse = |bytes: &'static [u8], what: &str| {
                FontRef::try_from_slice(bytes).inspect_err(|e| log::error!("Embedded {what} font unusable: {e}")).ok()
            };
            Some(Fonts { regular: parse(REGULAR_TTF, "regular")?, bold: parse(BOLD_TTF, "bold")? })
        })
        .as_ref()
}

fn face(bold: bool) -> Option<&'static FontRef<'static>> {
    fonts().map(|f| if bold { &f.bold } else { &f.regular })
}

fn clamp_px(px: u16) -> u16 {
    px.clamp(MIN_PX, MAX_PX)
}

/// The bitmap font's scale standing in for `px` when the TrueType faces are missing.
fn fallback_scale(px: u16) -> i32 {
    (i32::from(px) / 8).max(1)
}

/// Pen positions of each glyph of `text` and the total advance, kerning included.
fn layout(font: &FontRef<'static>, px: u16, text: &str) -> (Vec<(GlyphId, f32)>, f32) {
    let scaled = font.as_scaled(PxScale::from(f32::from(clamp_px(px))));
    let mut caret = 0.0f32;
    let mut prev: Option<GlyphId> = None;
    let mut glyphs = Vec::with_capacity(text.len());
    for ch in text.chars().filter(|c| !c.is_control()) {
        let id = scaled.glyph_id(ch);
        if let Some(p) = prev {
            caret += scaled.kern(p, id);
        }
        glyphs.push((id, caret));
        caret += scaled.h_advance(id);
        prev = Some(id);
    }
    (glyphs, caret)
}

/// Height of a line at `px`: ascent to descent.
fn line_height(font: &FontRef<'static>, px: u16) -> i32 {
    let scaled = font.as_scaled(PxScale::from(f32::from(clamp_px(px))));
    (scaled.ascent() - scaled.descent()).ceil() as i32
}

/// Width and height in pixels that `text` takes at `px` (pixel height of the em) in the regular or bold face.
pub fn measure_text(text: &str, px: u16, bold: bool) -> (i32, i32) {
    match face(bold) {
        Some(font) => {
            let (_, advance) = layout(font, px, text);
            (advance.ceil() as i32, line_height(font, px))
        }
        None => {
            let scale = fallback_scale(px);
            (hud::text_width(text, scale), 7 * scale)
        }
    }
}

/// Vertical pixel offset that places uppercase glyphs (measured on `'H'`) on the optical center of `line_height`.
/// Returns `0` when the embedded face is unavailable.
pub fn visual_center_offset(px: u16, bold: bool) -> i32 {
    let Some(font) = face(bold) else { return 0 };
    let scale = PxScale::from(f32::from(clamp_px(px)));
    let scaled = font.as_scaled(scale);
    let h_line = line_height(font, px) as f32;
    let glyph = scaled.glyph_id('H').with_scale_and_position(scale, point(0.0, scaled.ascent()));
    let Some(outlined) = font.outline_glyph(glyph) else { return 0 };
    let b = outlined.px_bounds();
    let cap_center = (b.min.y + b.max.y) * 0.5;
    ((h_line * 0.5) - cap_center).round() as i32
}

/// `text` as it fits in `max_w` pixels at `px`: whole if it fits, otherwise the longest prefix (cut between
/// characters, never inside one) followed by `…`. Empty when not even `…` fits.
pub fn truncate_text(text: &str, px: u16, bold: bool, max_w: i32) -> String {
    if measure_text(text, px, bold).0 <= max_w {
        return text.to_string();
    }
    let ellipsis_w = measure_text(&ELLIPSIS.to_string(), px, bold).0;
    if ellipsis_w > max_w {
        return String::new();
    }
    // The widths of prefixes only grow, so the longest one that fits is found by bisection over char boundaries.
    let bounds: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
    let fits = |n: usize| {
        let cut = bounds.get(n).copied().unwrap_or(text.len());
        measure_text(text[..cut].trim_end(), px, bold).0 + ellipsis_w <= max_w
    };
    let (mut lo, mut hi) = (0usize, bounds.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if fits(mid) { lo = mid } else { hi = mid - 1 }
    }
    let cut = bounds.get(lo).copied().unwrap_or(text.len());
    format!("{}{ELLIPSIS}", text[..cut].trim_end())
}

/// A rasterized line: width, height and white pixels whose alpha is the glyph coverage, as `RGBA8888` words.
struct Raster {
    w: u32,
    h: u32,
    pixels: Vec<u8>,
}

fn rasterize(text: &str, px: u16, bold: bool) -> Option<Raster> {
    let font = face(bold)?;
    let (glyphs, advance) = layout(font, px, text);
    let scale = PxScale::from(f32::from(clamp_px(px)));
    let ascent = font.as_scaled(scale).ascent();
    let w = u32::try_from((advance.ceil() as i32).max(1) + 2 * RASTER_PAD).ok()?;
    let h = u32::try_from(line_height(font, px).max(1)).ok()?;
    let mut alpha = vec![0u8; (w as usize).checked_mul(h as usize)?];
    for (id, x) in glyphs {
        let glyph = id.with_scale_and_position(scale, point(x + RASTER_PAD as f32, ascent));
        let Some(outlined) = font.outline_glyph(glyph) else { continue };
        let bounds = outlined.px_bounds();
        outlined.draw(|gx, gy, coverage| {
            let px_x = bounds.min.x as i64 + i64::from(gx);
            let px_y = bounds.min.y as i64 + i64::from(gy);
            if px_x < 0 || px_y < 0 || px_x >= i64::from(w) || px_y >= i64::from(h) {
                return;
            }
            let idx = px_y as usize * w as usize + px_x as usize;
            let a = (coverage.clamp(0.0, 1.0) * 255.0).round() as u8;
            if let Some(slot) = alpha.get_mut(idx) {
                *slot = (*slot).max(a);
            }
        });
    }
    // RGBA8888 is a packed 32-bit word: written in native byte order it is right on any machine.
    let pixels = alpha.iter().flat_map(|&a| (0xFFFF_FF00u32 | u32::from(a)).to_ne_bytes()).collect();
    Some(Raster { w, h, pixels })
}

/// A cached line of text.
pub struct CachedText<'a> {
    texture: Texture<'a>,
    w: u32,
    h: u32,
}

/// Rasterized lines of text by size and weight, then by the text itself (so a hit allocates nothing), at most
/// `MAX_CACHE` in all. Borrows the canvas's texture creator rather than living inside `SdlApp`, so it needs no
/// self-referential lifetimes; each screen makes its own.
pub struct FontCache<'a, T: 'a = WindowContext> {
    creator: &'a TextureCreator<T>,
    entries: HashMap<(u16, bool), HashMap<String, CachedText<'a>>>,
    len: usize,
    /// Lines that could not be made into a texture; they are drawn with the bitmap font instead.
    failed: usize,
}

impl<'a, T: 'a> FontCache<'a, T> {
    pub fn new(creator: &'a TextureCreator<T>) -> Self {
        Self { creator, entries: HashMap::new(), len: 0, failed: 0 }
    }

    /// Textures held now; never more than `MAX_CACHE`.
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.len
    }

    /// The texture for `text`, made on first use. Starts over when full. `None` for empty text, or if SDL refused
    /// the texture.
    fn entry(&mut self, text: &str, px: u16, bold: bool) -> Option<&mut CachedText<'a>> {
        if text.is_empty() {
            return None;
        }
        let px = clamp_px(px);
        let known = self.entries.get(&(px, bold)).is_some_and(|m| m.contains_key(text));
        if !known {
            if self.len >= MAX_CACHE {
                // Dropping the textures frees their VRAM at once; the next frame makes only what it draws.
                self.entries.clear();
                self.len = 0;
            }
            let raster = rasterize(text, px, bold)?;
            let made = self
                .creator
                .create_texture_static(PixelFormatEnum::RGBA8888, raster.w, raster.h)
                .map_err(|e| e.to_string())
                .and_then(|mut tex| {
                    tex.update(None, &raster.pixels, raster.w as usize * 4).map_err(|e| e.to_string())?;
                    tex.set_blend_mode(BlendMode::Blend);
                    Ok(tex)
                });
            let texture = match made {
                Ok(tex) => tex,
                Err(e) => {
                    self.failed += 1;
                    if self.failed == 1 {
                        log::warn!("Text texture not made ({e}); drawing text with the bitmap font");
                    }
                    return None;
                }
            };
            self.entries
                .entry((px, bold))
                .or_default()
                .insert(text.to_string(), CachedText { texture, w: raster.w, h: raster.h });
            self.len += 1;
        }
        self.entries.get_mut(&(px, bold))?.get_mut(text)
    }

    /// Draws `text` with its top-left corner at `(x, y)` on any canvas that `creator` made textures for. `false`
    /// when there was nothing to draw or no texture.
    pub(crate) fn blit<R: RenderTarget<Context = T>>(
        &mut self,
        canvas: &mut Canvas<R>,
        (x, y): (i32, i32),
        text: &str,
        px: u16,
        bold: bool,
        color: Color,
    ) -> bool {
        let Some(entry) = self.entry(text, px, bold) else { return false };
        entry.texture.set_color_mod(color.r, color.g, color.b);
        entry.texture.set_alpha_mod(color.a);
        let dst = Rect::new(x - RASTER_PAD, y, entry.w, entry.h);
        canvas.copy(&entry.texture, None, Some(dst)).is_ok()
    }
}

impl<'a> FontCache<'a, WindowContext> {
    /// Draws `text` at `px` with its top-left corner at (`x`, `y`); returns the width it takes.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_text(
        &mut self,
        canvas: &mut Canvas<Window>,
        x: i32,
        y: i32,
        text: &str,
        px: u16,
        bold: bool,
        color: Color,
    ) -> i32 {
        if text.is_empty() {
            return 0;
        }
        if !self.blit(canvas, (x, y), text, px, bold, color) {
            let scale = fallback_scale(px);
            let (_, h) = measure_text(text, px, bold);
            hud::draw_text(canvas, x, y + (h - 7 * scale).max(0) / 2, scale, text, color);
        }
        measure_text(text, px, bold).0
    }

    /// `draw_text` cut with `…` to `max_w`; returns the width drawn.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_text_truncated(
        &mut self,
        canvas: &mut Canvas<Window>,
        x: i32,
        y: i32,
        text: &str,
        px: u16,
        bold: bool,
        max_w: i32,
        color: Color,
    ) -> i32 {
        if measure_text(text, px, bold).0 <= max_w {
            return self.draw_text(canvas, x, y, text, px, bold, color);
        }
        if face(bold).is_none() {
            // No embedded face: the bitmap font cuts with its own `..`, which it can draw (it has no `…`).
            let scale = fallback_scale(px);
            hud::draw_text_truncated(canvas, x, y, scale, text, max_w, color);
            return hud::text_width(&hud::truncate_to_width(text, scale, max_w), scale);
        }
        let cut = truncate_text(text, px, bold, max_w);
        self.draw_text(canvas, x, y, &cut, px, bold, color)
    }

    /// `text` centered in `rect` both ways, cut with `…` to its width.
    pub fn draw_text_centered(
        &mut self,
        canvas: &mut Canvas<Window>,
        rect: Rect,
        text: &str,
        px: u16,
        bold: bool,
        color: Color,
    ) {
        let max_w = i32::try_from(rect.width()).unwrap_or(i32::MAX);
        let cut = truncate_text(text, px, bold, max_w);
        let (w, h) = measure_text(&cut, px, bold);
        let x = rect.x() + (max_w - w).max(0) / 2;
        let y = rect.y()
            + (i32::try_from(rect.height()).unwrap_or(i32::MAX) - h) / 2
            + visual_center_offset(px, bold);
        self.draw_text(canvas, x, y, &cut, px, bold, color);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_embedded_faces_parse() {
        assert!(fonts().is_some(), "both Noto Sans faces must parse");
    }

    #[test]
    fn measuring_grows_with_text_and_size() {
        let (w, h) = measure_text("StreamDeck", 20, false);
        assert!(w > 50 && h >= 20, "{w}x{h}");
        assert_eq!(measure_text("", 20, false).0, 0);
        // Longer text and larger sizes never measure narrower.
        let mut last = 0;
        for n in 1..=24 {
            let w = measure_text(&"Ab".repeat(n), 18, false).0;
            assert!(w > last, "{n} pairs measured {w} after {last}");
            last = w;
        }
        let mut last = 0;
        for px in (8..=64).step_by(4) {
            let (w, h) = measure_text("Steam Deck", px, false);
            assert!(w > last && h > 0, "{px}px measured {w}");
            last = w;
        }
        // Mixed case reads as proportional type: an `i` is far narrower than an `M`.
        assert!(measure_text("iiii", 20, false).0 * 2 < measure_text("MMMM", 20, false).0);
    }

    #[test]
    fn bold_is_wider_than_regular() {
        let regular = measure_text("Your Paired PCs", 20, false).0;
        let bold = measure_text("Your Paired PCs", 20, true).0;
        assert!(bold > regular, "bold {bold} vs regular {regular}");
    }

    #[test]
    fn truncation_respects_the_width_and_char_boundaries() {
        let long = "The Elder Scrolls V: Skyrim Special Edition — Anniversary Upgrade";
        for max_w in [0, 5, 12, 30, 80, 160, 320] {
            let cut = truncate_text(long, 16, false, max_w);
            assert!(measure_text(&cut, 16, false).0 <= max_w, "{cut:?} wider than {max_w}");
            if !cut.is_empty() {
                assert!(cut.ends_with(ELLIPSIS), "{cut:?}");
                assert!(long.starts_with(cut.trim_end_matches(ELLIPSIS)), "{cut:?} is not a prefix");
            }
        }
        // What fits is left alone.
        assert_eq!(truncate_text("Desktop", 16, false, 1000), "Desktop");
        // Multi-byte text is cut between characters, never inside one.
        let unicode = "ゼルダの伝説 ブレス オブ ザ ワイルド — Ünïcödé Ωmega";
        for max_w in (10..200).step_by(7) {
            let cut = truncate_text(unicode, 18, true, max_w);
            assert!(measure_text(&cut, 18, true).0 <= max_w);
            assert!(unicode.starts_with(cut.trim_end_matches(ELLIPSIS)));
        }
        // Too narrow even for the ellipsis: nothing.
        assert_eq!(truncate_text(long, 40, false, 2), "");
    }

    #[test]
    fn rasterized_lines_have_coverage_and_padding() {
        let r = rasterize("Pair", 24, true).expect("raster");
        let (w, h) = measure_text("Pair", 24, true);
        assert_eq!((r.w as i32, r.h as i32), (w + 2 * RASTER_PAD, h));
        assert_eq!(r.pixels.len(), (r.w * r.h * 4) as usize);
        let words: Vec<u32> = r.pixels.as_chunks::<4>().0.iter().map(|c| u32::from_ne_bytes(*c)).collect();
        assert!(words.iter().all(|w| w >> 8 == 0x00FF_FFFF), "white everywhere, coverage in alpha");
        assert!(words.iter().any(|w| w & 0xFF == 0xFF), "solid stems");
        assert!(words.iter().any(|w| (1..0xFF).contains(&(w & 0xFF))), "anti-aliased edges");
    }

    #[test]
    fn the_cache_never_holds_more_than_its_bound() {
        // A software renderer on a plain surface: no window, display or GPU needed.
        let surface = sdl2::surface::Surface::new(64, 64, PixelFormatEnum::RGBA8888).expect("surface");
        let mut canvas = surface.into_canvas().expect("software canvas");
        let creator = canvas.texture_creator();
        let mut cache = FontCache::new(&creator);
        for i in 0..(MAX_CACHE + 40) {
            assert!(cache.blit(&mut canvas, (0, 0), &format!("Game #{i}"), 14, false, Color::WHITE));
            assert!(cache.len() <= MAX_CACHE, "{} textures after {i}", cache.len());
        }
        // A hit adds nothing.
        let before = cache.len();
        assert!(cache.blit(&mut canvas, (0, 0), &format!("Game #{}", MAX_CACHE + 39), 14, false, Color::WHITE));
        assert_eq!(cache.len(), before);
        assert!(!cache.blit(&mut canvas, (0, 0), "", 14, false, Color::WHITE), "nothing to draw");
    }
}
