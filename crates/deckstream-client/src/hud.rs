use sdl2::pixels::Color;
use sdl2::rect::Rect;
use sdl2::render::Canvas;
use sdl2::video::Window;

/// Complete 5x7 ASCII bitmap font for crisp zero-dependency HUD & Launcher rendering.
fn glyph_rows(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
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
        _ => [0x00; 7],
    }
}

pub fn text_width(text: &str, scale: i32) -> i32 {
    let n = text.chars().count() as i32;
    if n == 0 {
        0
    } else {
        n * 6 * scale - scale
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

/// Draws text truncated cleanly with `...` if it exceeds `max_width_px`.
pub fn draw_text_truncated(
    canvas: &mut Canvas<Window>,
    x: i32,
    y: i32,
    scale: i32,
    text: &str,
    max_width_px: i32,
    color: Color,
) {
    let char_w = 6 * scale;
    let max_chars = ((max_width_px + scale) / char_w).max(1) as usize;
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        draw_text(canvas, x, y, scale, text, color);
    } else if max_chars <= 3 {
        let s: String = chars.into_iter().take(max_chars).collect();
        draw_text(canvas, x, y, scale, &s, color);
    } else {
        let mut s: String = chars.into_iter().take(max_chars - 2).collect();
        s.push_str("..");
        draw_text(canvas, x, y, scale, &s, color);
    }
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
    let char_w = 6 * scale;
    let char_h = 7 * scale;
    let pad_x = 10;
    let pad_y = 6;
    let dot_space = 14;
    let bg_w = (text.chars().count() as i32) * char_w + pad_x * 2 + dot_space;
    let bg_h = char_h + pad_y * 2;

    canvas.set_blend_mode(sdl2::render::BlendMode::Blend);

    // Subtle dark frosted-glass pill background
    canvas.set_draw_color(Color::RGBA(8, 12, 18, 185));
    let _ = canvas.fill_rect(Rect::new(x, y, bg_w as u32, bg_h as u32));

    // Left accent strip + subtle outer hairline
    canvas.set_draw_color(Color::RGBA(accent.r, accent.g, accent.b, 220));
    let _ = canvas.fill_rect(Rect::new(x, y, 3, bg_h as u32));
    canvas.set_draw_color(Color::RGBA(255, 255, 255, 32));
    let _ = canvas.draw_rect(Rect::new(x, y, bg_w as u32, bg_h as u32));

    // Live health status dot
    let dot_size = (scale * 4).max(6) as u32;
    let dot_y = y + (bg_h - dot_size as i32) / 2;
    canvas.set_draw_color(accent);
    let _ = canvas.fill_rect(Rect::new(x + pad_x, dot_y, dot_size, dot_size));

    draw_text(
        canvas,
        x + pad_x + dot_space,
        y + pad_y,
        scale,
        text,
        Color::RGBA(236, 242, 248, 245),
    );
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
}
