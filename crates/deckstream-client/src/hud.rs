use sdl2::pixels::Color;
use sdl2::rect::Rect;
use sdl2::render::Canvas;
use sdl2::video::Window;
use std::borrow::Cow;

/// Maps typographic punctuation and accented Latin letters onto the ASCII glyph that reads the same, so game titles,
/// host names and messages never render a blank hole. Always one char for one char, so widths stay `text_width`'s.
pub fn normalize_glyph_char(ch: char) -> char {
    match ch {
        '\u{2014}' | '\u{2013}' | '\u{2212}' | '\u{2010}' | '\u{2011}' => '-',
        '\u{2019}' | '\u{2018}' | '\u{201A}' => '\'',
        '\u{201C}' | '\u{201D}' | '\u{201E}' => '"',
        '\u{2026}' | '\u{00B7}' | '\u{2022}' => '.',
        '\u{00D7}' => 'X',
        '\u{00A0}' => ' ',
        'á' | 'à' | 'â' | 'ä' | 'ã' | 'å' | 'Á' | 'À' | 'Â' | 'Ä' | 'Ã' | 'Å' => 'A',
        'é' | 'è' | 'ê' | 'ë' | 'É' | 'È' | 'Ê' | 'Ë' => 'E',
        'í' | 'ì' | 'î' | 'ï' | 'Í' | 'Ì' | 'Î' | 'Ï' => 'I',
        'ó' | 'ò' | 'ô' | 'ö' | 'õ' | 'ø' | 'Ó' | 'Ò' | 'Ô' | 'Ö' | 'Õ' | 'Ø' => 'O',
        'ú' | 'ù' | 'û' | 'ü' | 'Ú' | 'Ù' | 'Û' | 'Ü' => 'U',
        'ñ' | 'Ñ' => 'N',
        'ç' | 'Ç' => 'C',
        'ý' | 'ÿ' | 'Ý' | 'Ÿ' => 'Y',
        other => other,
    }
}

/// Complete 5x7 ASCII bitmap font for crisp zero-dependency HUD & Launcher rendering.
fn glyph_rows(ch: char) -> [u8; 7] {
    match normalize_glyph_char(ch).to_ascii_uppercase() {
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F],
        '3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x0E, 0x10, 0x1E, 0x11, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        ',' => [0x00, 0x00, 0x00, 0x00, 0x04, 0x04, 0x08],
        ':' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00],
        ';' => [0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x08],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        '~' => [0x00, 0x00, 0x08, 0x15, 0x02, 0x00, 0x00],
        '!' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
        '?' => [0x0E, 0x11, 0x01, 0x06, 0x04, 0x00, 0x04],
        '%' => [0x19, 0x19, 0x02, 0x04, 0x08, 0x13, 0x13],
        '|' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        '/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
        '\\' => [0x10, 0x08, 0x08, 0x04, 0x02, 0x02, 0x01],
        '[' => [0x0E, 0x08, 0x08, 0x08, 0x08, 0x08, 0x0E],
        ']' => [0x0E, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0E],
        '(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        ')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        '+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        '=' => [0x00, 0x00, 0x1F, 0x00, 0x1F, 0x00, 0x00],
        '<' => [0x02, 0x04, 0x08, 0x10, 0x08, 0x04, 0x02],
        '>' => [0x08, 0x04, 0x02, 0x01, 0x02, 0x04, 0x08],
        '\'' => [0x04, 0x04, 0x08, 0x00, 0x00, 0x00, 0x00],
        '"' => [0x0A, 0x0A, 0x00, 0x00, 0x00, 0x00, 0x00],
        '&' => [0x0C, 0x12, 0x14, 0x08, 0x15, 0x12, 0x0D],
        '#' => [0x0A, 0x0A, 0x1F, 0x0A, 0x1F, 0x0A, 0x0A],
        '@' => [0x0E, 0x11, 0x17, 0x15, 0x17, 0x10, 0x0E],
        '*' => [0x00, 0x04, 0x15, 0x0E, 0x15, 0x04, 0x00],
        '^' => [0x04, 0x0A, 0x11, 0x00, 0x00, 0x00, 0x00],
        '$' => [0x04, 0x0F, 0x14, 0x0E, 0x05, 0x1E, 0x04],
        '{' => [0x02, 0x04, 0x04, 0x08, 0x04, 0x04, 0x02],
        '}' => [0x08, 0x04, 0x04, 0x02, 0x04, 0x04, 0x08],
        '`' => [0x08, 0x04, 0x02, 0x00, 0x00, 0x00, 0x00],
        _ => [0x00; 7],
    }
}

pub fn text_width(text: &str, scale: i32) -> i32 {
    let n = i32::try_from(text.chars().count()).unwrap_or(i32::MAX);
    if n == 0 {
        0
    } else {
        n.saturating_mul(6).saturating_mul(scale).saturating_sub(scale)
    }
}

/// The longest prefix of `text` that `draw_text` at `scale` keeps within `max_width_px`, ending in `..` when cut.
/// Cuts on char boundaries only. Too narrow for a single glyph, it is empty.
pub fn truncate_to_width(text: &str, scale: i32, max_width_px: i32) -> Cow<'_, str> {
    let scale = scale.max(1);
    if text_width(text, scale) <= max_width_px {
        return Cow::Borrowed(text);
    }
    // n glyphs take 6 * n * scale - scale pixels.
    let max_chars = usize::try_from(max_width_px.saturating_add(scale) / (6 * scale)).unwrap_or(0);
    let prefix = |n: usize| text.char_indices().nth(n).map_or(text, |(i, _)| &text[..i]);
    if max_chars <= 3 {
        Cow::Borrowed(prefix(max_chars))
    } else {
        Cow::Owned(format!("{}..", prefix(max_chars - 2)))
    }
}

/// The glyph pixels of `text` at `scale`, with each row's horizontally adjacent lit pixels merged into one rect.
fn text_rects(x: i32, y: i32, scale: i32, text: &str) -> Vec<Rect> {
    let mut rects = Vec::with_capacity(text.len() * 7);
    let mut cx = x;
    for ch in text.chars() {
        for (ry, row) in glyph_rows(ch).iter().enumerate() {
            let mut rx = 0;
            while rx < 5 {
                if row & (1 << (4 - rx)) == 0 {
                    rx += 1;
                    continue;
                }
                let start = rx;
                while rx < 5 && row & (1 << (4 - rx)) != 0 {
                    rx += 1;
                }
                rects.push(Rect::new(
                    cx + start * scale,
                    y + ry as i32 * scale,
                    ((rx - start) * scale) as u32,
                    scale as u32,
                ));
            }
        }
        cx += 6 * scale;
    }
    rects
}

pub fn draw_text(
    canvas: &mut Canvas<Window>,
    x: i32,
    y: i32,
    scale: i32,
    text: &str,
    color: Color,
) {
    canvas.set_draw_color(color);
    let rects = text_rects(x, y, scale, text);
    if !rects.is_empty() {
        let _ = canvas.fill_rects(&rects);
    }
}

/// Draws text truncated cleanly with `..` if it exceeds `max_width_px`.
pub fn draw_text_truncated(
    canvas: &mut Canvas<Window>,
    x: i32,
    y: i32,
    scale: i32,
    text: &str,
    max_width_px: i32,
    color: Color,
) {
    draw_text(canvas, x, y, scale, &truncate_to_width(text, scale, max_width_px), color);
}

const PILL_PAD_X: i32 = 10;
const PILL_PAD_Y: i32 = 6;

/// The status dot's side and the room it takes before the text: 14 px at scale 1, 16 at 2, 20 at 3.
fn pill_dot(scale: i32) -> (i32, i32) {
    let dot_size = scale.saturating_mul(4).max(6);
    (dot_size, dot_size + 8)
}

/// Width and height of the pill `draw_hud_pill` draws for `text` at `scale`: the one source of pill geometry.
pub fn hud_pill_size(text: &str, scale: i32) -> (i32, i32) {
    let scale = scale.max(1);
    let (_, dot_space) = pill_dot(scale);
    let w = text_width(text, scale)
        .saturating_add(PILL_PAD_X * 2)
        .saturating_add(dot_space);
    (w, 7 * scale + PILL_PAD_Y * 2)
}

/// The largest scale up to `preferred_scale` at which `text`'s pill fits in `max_width_px`; failing even scale 1, the
/// text cut with `..` so its scale-1 pill fits. Narrower than an empty pill (34 px), the text is empty.
pub fn fit_pill_text(text: &str, preferred_scale: i32, max_width_px: i32) -> (i32, String) {
    for scale in (1..=preferred_scale.max(1)).rev() {
        if hud_pill_size(text, scale).0 <= max_width_px {
            return (scale, text.to_string());
        }
    }
    let chrome = hud_pill_size("", 1).0;
    let room = max_width_px.saturating_sub(chrome);
    if room < 0 {
        return (1, String::new());
    }
    (1, truncate_to_width(text, 1, room).into_owned())
}

/// Background, accent strip, hairline and status dot of a pill `w` x `h` at (`x`, `y`).
fn draw_pill_frame(canvas: &mut Canvas<Window>, x: i32, y: i32, (w, h): (i32, i32), scale: i32, accent: Color) {
    let (w, h) = (w.max(1) as u32, h.max(1) as u32);
    canvas.set_blend_mode(sdl2::render::BlendMode::Blend);

    // Subtle dark frosted-glass pill background
    canvas.set_draw_color(Color::RGBA(8, 12, 18, 185));
    let _ = canvas.fill_rect(Rect::new(x, y, w, h));

    // Left accent strip + subtle outer hairline
    canvas.set_draw_color(Color::RGBA(accent.r, accent.g, accent.b, 220));
    let _ = canvas.fill_rect(Rect::new(x, y, 3, h));
    canvas.set_draw_color(Color::RGBA(255, 255, 255, 32));
    let _ = canvas.draw_rect(Rect::new(x, y, w, h));

    // Live health status dot
    let (dot_size, _) = pill_dot(scale);
    let dot_y = y + (h as i32 - dot_size) / 2;
    canvas.set_draw_color(accent);
    let _ = canvas.fill_rect(Rect::new(x + PILL_PAD_X, dot_y, dot_size as u32, dot_size as u32));
}

fn draw_pill_text(canvas: &mut Canvas<Window>, x: i32, y: i32, scale: i32, text: &str) {
    let (_, dot_space) = pill_dot(scale);
    draw_text(canvas, x + PILL_PAD_X + dot_space, y + PILL_PAD_Y, scale, text, Color::RGBA(236, 242, 248, 245));
}

/// Draws a sleek, minimal dark-glass floating telemetry pill with a color-coded live health indicator.
pub fn draw_hud_pill(
    canvas: &mut Canvas<Window>,
    x: i32,
    y: i32,
    scale: i32,
    text: &str,
    accent: Color,
) {
    let scale = scale.max(1);
    draw_pill_frame(canvas, x, y, hud_pill_size(text, scale), scale, accent);
    draw_pill_text(canvas, x, y, scale, text);
}

/// `draw_hud_pill` at the largest scale up to `preferred_scale` that fits `max_width_px`, cutting the text if need be.
/// Returns the size drawn, `(0, 0)` when there is no room for a pill at all.
pub fn draw_hud_pill_fitted(
    canvas: &mut Canvas<Window>,
    x: i32,
    y: i32,
    preferred_scale: i32,
    max_width_px: i32,
    text: &str,
    accent: Color,
) -> (i32, i32) {
    let (scale, fitted) = fit_pill_text(text, preferred_scale, max_width_px);
    let size = hud_pill_size(&fitted, scale);
    if size.0 > max_width_px {
        return (0, 0);
    }
    draw_hud_pill(canvas, x, y, scale, &fitted, accent);
    size
}

/// Height of the solid progress bar along a progress pill's bottom edge.
const PROGRESS_BAR_H: i32 = 4;

/// A fitted HUD pill with a faint accent wash and a solid accent bar along its bottom edge, filled to `progress`
/// (clamped to 0..=1). Drawn at `at`; returns the size drawn, `(0, 0)` when there is no room for a pill at all.
pub fn draw_progress_pill(
    canvas: &mut Canvas<Window>,
    at: (i32, i32),
    scale: i32,
    max_width_px: i32,
    text: &str,
    progress: f32,
    accent: Color,
) -> (i32, i32) {
    let (x, y) = at;
    let (scale, fitted) = fit_pill_text(text, scale, max_width_px);
    let (w, h) = hud_pill_size(&fitted, scale);
    if w > max_width_px {
        return (0, 0);
    }
    draw_pill_frame(canvas, x, y, (w, h), scale, accent);
    canvas.set_draw_color(Color::RGBA(accent.r, accent.g, accent.b, 34));
    let _ = canvas.fill_rect(Rect::new(x + 3, y + 1, (w - 4).max(1) as u32, (h - 2).max(1) as u32));

    let bar_y = y + h - PROGRESS_BAR_H;
    canvas.set_draw_color(Color::RGBA(255, 255, 255, 40));
    let _ = canvas.fill_rect(Rect::new(x, bar_y, w as u32, PROGRESS_BAR_H as u32));
    let filled = progress_fill_px(progress, w);
    if filled > 0 {
        canvas.set_draw_color(accent);
        let _ = canvas.fill_rect(Rect::new(x, bar_y, filled as u32, PROGRESS_BAR_H as u32));
    }
    draw_pill_text(canvas, x, y, scale, &fitted);
    (w, h)
}

/// How many of `width` pixels a progress bar at `progress` fills; NaN counts as empty.
fn progress_fill_px(progress: f32, width: i32) -> i32 {
    let p = if progress.is_nan() { 0.0 } else { progress.clamp(0.0, 1.0) };
    ((width.max(0) as f32) * p).round() as i32
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// Every pixel the per-pixel glyph bitmap lights, as drawn one `scale`x`scale` square per lit bit.
    fn lit_pixels(x: i32, y: i32, scale: i32, text: &str) -> HashSet<(i32, i32)> {
        let mut lit = HashSet::new();
        for (i, ch) in text.chars().enumerate() {
            let cx = x + i as i32 * 6 * scale;
            for (ry, row) in glyph_rows(ch).iter().enumerate() {
                for rx in 0..5 {
                    if row & (1 << (4 - rx)) != 0 {
                        for dy in 0..scale {
                            for dx in 0..scale {
                                lit.insert((cx + rx * scale + dx, y + ry as i32 * scale + dy));
                            }
                        }
                    }
                }
            }
        }
        lit
    }

    #[test]
    fn text_rects_matches_exact_glyph_pixels_and_merges_runs() {
        let samples = [
            "GAME 90FPS | HEVC 90FPS | 45.2MBPS | 3.1MS | LOSS 0.0% | WI-FI 6E",
            "EST ~4.5MS | DEC 1.2MS | DRAW 0.8MS | JIT 0.3MS | FEC 12 NACK 3 | CAP 60M | SMOOTH",
            "NO NEW PICTURE FOR 3 S - THE WI-FI LOSES 12% OF IT",
            "deckstream [lan] #@&*^~ <>=+ ()/\\ ?!",
            "W",
        ];
        for scale in [1, 2, 3] {
            for (x, y) in [(0, 0), (12, 36), (-7, 5)] {
                for text in samples {
                    let rects = text_rects(x, y, scale, text);
                    let expected = lit_pixels(x, y, scale, text);
                    let mut covered = HashSet::new();
                    let mut area = 0;
                    for r in &rects {
                        assert_eq!(r.height(), scale as u32, "one glyph row per rect in {text:?}");
                        for py in r.y()..r.y() + r.height() as i32 {
                            for px in r.x()..r.x() + r.width() as i32 {
                                covered.insert((px, py));
                                area += 1;
                            }
                        }
                    }
                    assert_eq!(covered, expected, "pixels differ for {text:?} at scale {scale}");
                    assert_eq!(area, covered.len(), "rects overlap for {text:?} at scale {scale}");
                    let lit_bits = expected.len() / (scale * scale) as usize;
                    assert!(rects.len() < lit_bits, "{} rects for {lit_bits} lit bits in {text:?}", rects.len());
                }
            }
        }
    }

    #[test]
    fn text_rects_is_empty_without_lit_pixels() {
        assert!(text_rects(0, 0, 1, "").is_empty());
        assert!(text_rects(0, 0, 2, "   ").is_empty());
        // A full glyph row is one rect, five pixels wide.
        let rects = text_rects(10, 20, 2, "-");
        assert_eq!(rects, vec![Rect::new(10, 26, 10, 2)]);
    }

    #[test]
    fn unicode_punctuation_and_accents_draw_their_ascii_look_alikes() {
        for (fancy, plain) in [
            ('\u{2014}', '-'),
            ('\u{2013}', '-'),
            ('\u{2212}', '-'),
            ('\u{2019}', '\''),
            ('\u{2018}', '\''),
            ('\u{201C}', '"'),
            ('\u{201D}', '"'),
            ('\u{2026}', '.'),
            ('\u{2022}', '.'),
            ('\u{00D7}', 'X'),
            ('é', 'E'),
            ('É', 'E'),
            ('ö', 'O'),
            ('Ø', 'O'),
            ('á', 'A'),
            ('ñ', 'N'),
            ('ü', 'U'),
            ('ç', 'C'),
            ('ÿ', 'Y'),
            ('í', 'I'),
        ] {
            assert_eq!(normalize_glyph_char(fancy).to_ascii_uppercase(), plain, "{fancy:?}");
            assert_eq!(glyph_rows(fancy), glyph_rows(plain), "{fancy:?} draws like {plain:?}");
            assert_ne!(glyph_rows(fancy), [0; 7], "{fancy:?} is not a blank hole");
        }
        // ASCII passes through untouched.
        for ch in ['a', 'Z', '0', ' ', '-', '|'] {
            assert_eq!(normalize_glyph_char(ch), ch);
        }
    }

    #[test]
    fn every_printable_ascii_char_has_a_glyph() {
        for ch in '!'..='~' {
            assert_ne!(glyph_rows(ch), [0; 7], "{ch:?} would render as a blank hole");
        }
        for ch in ['$', '{', '}', '`'] {
            let distinct: HashSet<[u8; 7]> = ['$', '{', '}', '`', '(', ')', '\''].map(glyph_rows).into_iter().collect();
            assert_eq!(distinct.len(), 7, "{ch:?} must not reuse another glyph");
        }
        // The connect splash's em-dash line has no holes left.
        let line = "CHECK PAIRING KEY / HOST \u{2014} RETRYING...";
        assert!(line.chars().filter(|c| *c != ' ').all(|c| glyph_rows(c) != [0; 7]));
    }

    #[test]
    fn hud_pill_size_scales_padding_and_dot() {
        // 3 glyphs: 17 px at scale 1, 34 at 2, 51 at 3; padding 20; dot room 14 / 16 / 20.
        assert_eq!(hud_pill_size("ABC", 1), (17 + 20 + 14, 19));
        assert_eq!(hud_pill_size("ABC", 2), (34 + 20 + 16, 26));
        assert_eq!(hud_pill_size("ABC", 3), (51 + 20 + 20, 33));
        assert_eq!(hud_pill_size("", 1), (34, 19));
        // Width follows glyphs, not bytes.
        assert_eq!(hud_pill_size("\u{2014}é", 1), hud_pill_size("-E", 1));
        // Nonsense scales draw at scale 1 instead of collapsing.
        assert_eq!(hud_pill_size("ABC", 0), hud_pill_size("ABC", 1));
    }

    #[test]
    fn fit_pill_text_keeps_the_pill_within_its_width() {
        let long = "NO NEW PICTURE FOR 12 S - THE WI-FI DELAYS IT BY 5.6 S";
        // Room to spare: the preferred scale and the whole text.
        assert_eq!(fit_pill_text(long, 2, 10_000), (2, long.to_string()));
        // Too wide at 2, fine at 1.
        let at1 = hud_pill_size(long, 1).0;
        assert_eq!(fit_pill_text(long, 2, at1), (1, long.to_string()));
        // Neither: cut with "..".
        let (scale, cut) = fit_pill_text(long, 2, at1 - 1);
        assert_eq!(scale, 1);
        assert!(cut.ends_with("..") && long.starts_with(&cut[..cut.len() - 2]), "{cut:?}");
        // Multi-byte text is cut on char boundaries.
        let accented = "ÉÉÉÉÉÉÉÉÉÉ \u{2014} PÓKÉMON ÑÜ \u{2026} \u{201C}QUOTED\u{201D}";
        for text in [long, accented, "A", ""] {
            for max in 0..400 {
                for preferred in [0, 1, 2, 3] {
                    let (scale, fitted) = fit_pill_text(text, preferred, max);
                    assert!((1..=preferred.max(1)).contains(&scale));
                    if max >= hud_pill_size("", 1).0 {
                        assert!(hud_pill_size(&fitted, scale).0 <= max, "{fitted:?} at {scale} in {max}");
                    } else {
                        assert!(fitted.is_empty(), "{fitted:?} has no room in {max}");
                    }
                }
            }
        }
    }

    #[test]
    fn truncate_to_width_never_exceeds_its_width() {
        let text = "LAUNCHING THE ELDER SCROLLS V: SKYRIM SPECIAL ÉDITION \u{2014} ANNIVERSARY";
        for scale in [1, 2, 3] {
            for max in -5..700 {
                let cut = truncate_to_width(text, scale, max);
                assert!(text_width(&cut, scale) <= max.max(0), "{cut:?} at {scale} in {max}");
            }
        }
        assert_eq!(truncate_to_width("ABC", 1, 17), "ABC");
        assert_eq!(truncate_to_width("ABCDEFGH", 1, 29), "ABC..");
    }

    #[test]
    fn progress_fill_clamps() {
        assert_eq!(progress_fill_px(-1.0, 200), 0);
        assert_eq!(progress_fill_px(f32::NAN, 200), 0);
        assert_eq!(progress_fill_px(0.5, 200), 100);
        assert_eq!(progress_fill_px(7.0, 200), 200);
        assert_eq!(progress_fill_px(1.0, -3), 0);
    }
}
